//! End-to-end (#12207): which credential the agent `gh` front gives each
//! call. In a session the daemon pointed at its published gateway profiles
//! (`LOOM_GH_GATEWAY_DIR`) a read goes to the owner's gateway profile, and
//! with no gateway to a reader App from the daemon's root
//! (`LOOM_GH_READER_ROOT`); a write keeps the session's credential (the
//! writer) either way. Classified passthrough reads take the same order
//! (#12245), and a reader's fault reruns on the writer. The stub `next_gh` logs the `GH_CONFIG_DIR` it ran
//! under beside its argv, so the test reads off where each call went.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// `issue 42` answers `200` with an ETag; everything else succeeds quietly,
/// except under `$STUB_FAIL_DIR`, where every call fails with
/// `$STUB_FAIL_MSG` on stderr (default an edge `530`).
/// Each call logs `<GH_CONFIG_DIR>|<argv>`.
const STUB: &str = r#"#!/bin/sh
printf '%s|%s\n' "$GH_CONFIG_DIR" "$*" >> "$STUB_LOG"
if [ -n "$STUB_FAIL_DIR" ] && [ "$GH_CONFIG_DIR" = "$STUB_FAIL_DIR" ]; then
  echo "${STUB_FAIL_MSG:-HTTP 530}" >&2
  exit 1
fi
case "$*" in
  'api repos/acme/widget --jq .permissions // {}')
    echo '{"push":true}'
    exit 0
    ;;
  'api --include repos/acme/widget/issues/42')
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"v1"\r\n\r\n'
    printf '{"number": 42, "node_id": "I_1", "state": "open", "labels": []}\n'
    exit 0
    ;;
esac
echo ok
exit 0
"#;

const VIEW: &[&str] = &[
    "issue",
    "view",
    "42",
    "-R",
    "acme/widget",
    "--json",
    "state",
];
const COMMENT: &[&str] = &[
    "issue",
    "comment",
    "42",
    "-R",
    "acme/widget",
    "--body",
    "hi",
];
const DIFF: &[&str] = &["pr", "diff", "42", "-R", "acme/widget"];
/// Champion's rollout-check listing (`defaults/docs/rollout-check.md`).
const SEARCH: &[&str] = &[
    "search",
    "issues",
    "--repo",
    "acme/widget",
    "--match",
    "comments",
    "\"rollout-check-pending\"",
    "--limit",
    "20",
    "--json",
    "number",
];
/// Doctor's PR read, with the host `gh repo view --json url` gives it
/// (`defaults/.claude/commands/loom/doctor-worktree.md`).
const HOST_VIEW: &[&str] = &[
    "pr",
    "view",
    "42",
    "--repo",
    "github.com/acme/widget",
    "--json",
    "state,body,comments",
];

fn private_dir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn private_file(p: &Path, body: &str) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for d in ["bin", "work", "tmp", "home", "writer", "ws/.loom"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let stub = root.path().join("next-gh");
        std::fs::write(&stub, STUB).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_loom-daemon"),
            root.path().join("bin").join("gh"),
        )
        .unwrap();
        Self { root }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// What the daemon publishes for `owner`: the base (marker naming this
    /// sandbox's `gh`) and one profile. Returns `(base, profile)`.
    fn publish_gateway(&self, owner: &str) -> (PathBuf, PathBuf) {
        let base = self.p("ws/.loom/gh-config-gateway");
        private_dir(&base);
        let gh = std::fs::canonicalize(self.p("next-gh")).unwrap();
        private_file(&base.join("gh-ok"), &gh.to_string_lossy());
        let profile = base.join(owner);
        private_dir(&profile);
        private_file(
            &profile.join("hosts.yml"),
            "github.com:\n    oauth_token: gp_test\n    api_host: gw.example.com\n",
        );
        (base, profile)
    }

    /// One reader App (`7`) in the roster, with a fresh token for `owner`.
    fn publish_reader(&self, owner: &str) -> PathBuf {
        std::fs::write(
            self.p("ws/.loom/config.json"),
            r#"{"forge": {"identities": {"readers": [{"appId": "7", "privateKeyPath": "/k/7.pem"}]}}}"#,
        )
        .unwrap();
        let dir = self.p(&format!("ws/.loom/gh-config-by-owner/{owner}/7"));
        private_dir(&dir);
        private_file(&dir.join("hosts.yml"), "github.com:\n    oauth_token: ghs_test\n");
        private_file(
            &dir.join("identity.json"),
            r#"{"appId": "7", "installationId": "70", "role": "reader", "expiresAt": "2099-01-01T00:00:00Z"}"#,
        );
        dir
    }

    fn gh(&self, args: &[&str], env: &[(&str, &Path)]) -> Output {
        self.run(&self.p("bin/gh"), args, env)
    }

    /// `loom-daemon <args>` run the way an agent session runs a subcommand
    /// (#12389), with the session's environment.
    fn cli(&self, args: &[&str], env: &[(&str, &Path)]) -> Output {
        self.run(Path::new(env!("CARGO_BIN_EXE_loom-daemon")), args, env)
    }

    fn run(&self, program: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(self.p("work"))
            .env("LOOM_GH_BIN", self.p("next-gh"))
            .env("STUB_LOG", self.p("calls.log"))
            .env("TMPDIR", self.p("tmp"))
            .env("XDG_CACHE_HOME", self.p("tmp/xdg-cache"))
            .env("HOME", self.p("home"))
            .env("LOOM_LISTING_CACHE_DIR", self.p("tmp/etag-cache"))
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            // The session's own credential: the writer.
            .env("GH_CONFIG_DIR", self.p("writer"))
            .stdin(Stdio::null());
        for k in [
            "LOOM_GH_NO_CACHE",
            "GH_CACHE_DISABLE",
            "LOOM_ETAG_LIST_DISABLE",
            "LOOM_GH_FRONT_ACTIVE",
            "LOOM_REPO",
            "GH_REPO",
            "GH_HOST",
            "GH_FORCE_TTY",
            "CLICOLOR_FORCE",
            "GH_DEBUG",
            "DEBUG",
            "LOOM_FORGE_CALL_STATS_DIR",
            "LOOM_GH_BOOKED",
            "LOOM_GH_GUARD",
            "LOOM_GH_SANCTIONED_SCRIPT",
            "LOOM_GH_UNSAFE",
            "LOOM_ROLE",
            "LOOM_SWEEP_ID",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "LOOM_PICK_JOURNAL",
            "LOOM_GH_GATEWAY_DIR",
            "LOOM_GH_READER_ROOT",
            "STUB_FAIL_DIR",
            "STUB_FAIL_MSG",
        ] {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    /// `GH_CONFIG_DIR` of each logged call whose argv contains `part`.
    fn dirs_with(&self, part: &str) -> Vec<PathBuf> {
        std::fs::read_to_string(self.p("calls.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('|'))
            .filter(|(_, argv)| argv.contains(part))
            .map(|(dir, _)| PathBuf::from(dir))
            .collect()
    }

    /// `GH_CONFIG_DIR` of each logged call whose argv starts with `prefix`.
    fn dirs_for(&self, prefix: &str) -> Vec<PathBuf> {
        std::fs::read_to_string(self.p("calls.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('|'))
            .filter(|(_, argv)| argv.starts_with(prefix))
            .map(|(dir, _)| PathBuf::from(dir))
            .collect()
    }
}

/// #12394: the read was shed — no reader could serve it, and the writer is
/// never used for a read.
fn shed(out: &Output) {
    assert_eq!(
        out.status.code(),
        Some(75),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("read shed"));
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn in_a_gateway_workspace_reads_go_to_the_gateway_and_writes_to_the_writer() {
    let sb = Sandbox::new();
    let (base, profile) = sb.publish_gateway("acme");
    let env = [("LOOM_GH_GATEWAY_DIR", base.as_path())];

    // A served read (ETag view): the facade's conditional GET.
    let view = sb.gh(VIEW, &env);
    ok(&view);
    assert_eq!(String::from_utf8_lossy(&view.stdout), "{\"state\":\"OPEN\"}\n");
    assert_eq!(
        sb.dirs_for("api --include repos/acme/widget/issues/42"),
        std::slice::from_ref(&profile)
    );

    // A classified passthrough read.
    ok(&sb.gh(DIFF, &env));
    assert_eq!(sb.dirs_for("pr diff"), [profile]);

    // A write keeps the session's credential.
    ok(&sb.gh(COMMENT, &env));
    assert_eq!(sb.dirs_for("issue comment"), [sb.p("writer")]);
}

#[test]
fn with_no_gateway_a_served_read_goes_to_a_reader_and_a_write_to_the_writer() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    let env = [("LOOM_GH_READER_ROOT", ws.as_path())];

    ok(&sb.gh(VIEW, &env));
    assert_eq!(sb.dirs_for("api --include repos/acme/widget/issues/42"), [reader]);

    ok(&sb.gh(COMMENT, &env));
    assert_eq!(sb.dirs_for("issue comment"), [sb.p("writer")]);
}

#[test]
fn with_no_gateway_a_passthrough_read_goes_to_a_reader_and_a_write_to_the_writer() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    let env = [("LOOM_GH_READER_ROOT", ws.as_path())];

    let diff = sb.gh(DIFF, &env);
    ok(&diff);
    assert_eq!(String::from_utf8_lossy(&diff.stdout), "ok\n");
    assert_eq!(sb.dirs_for("pr diff"), [reader]);

    ok(&sb.gh(COMMENT, &env));
    assert_eq!(sb.dirs_for("issue comment"), [sb.p("writer")]);
}

/// #17577: the two role reads the live ledger still showed on the writer.
#[test]
fn a_repo_search_and_a_host_qualified_read_never_use_the_writer() {
    for (args, logged) in [
        (SEARCH, "search issues"),
        (HOST_VIEW, "pr view 42 --repo github.com/acme/widget"),
    ] {
        let sb = Sandbox::new();
        let (base, gateway) = sb.publish_gateway("acme");
        let mut env = vec![("LOOM_GH_GATEWAY_DIR", base.as_path())];
        ok(&sb.gh(args, &env));
        assert_eq!(sb.dirs_for(logged), std::slice::from_ref(&gateway));

        // The gateway refuses and no reader is published: shed.
        env.extend([
            ("STUB_FAIL_DIR", gateway.as_path()),
            ("STUB_FAIL_MSG", Path::new("gh: Bad credentials (HTTP 401)")),
        ]);
        shed(&sb.gh(args, &env));
        assert_eq!(sb.dirs_for(logged), [gateway.clone(), gateway.clone()]);

        // With a reader, it answers.
        let reader = sb.publish_reader("acme");
        let ws = sb.p("ws");
        env.push(("LOOM_GH_READER_ROOT", &ws));
        ok(&sb.gh(args, &env));
        assert_eq!(sb.dirs_for(logged), [gateway.clone(), gateway.clone(), gateway, reader]);
    }

    // Doctor runs `worktree.sh` under the same value in `GH_REPO`.
    let sb = Sandbox::new();
    let (base, gateway) = sb.publish_gateway("acme");
    let env = [
        ("LOOM_GH_GATEWAY_DIR", base.as_path()),
        ("GH_REPO", Path::new("github.com/acme/widget")),
    ];
    ok(&sb.gh(&["api", "repos/{owner}/{repo}/pulls/42"], &env));
    assert_eq!(sb.dirs_for("api repos/{owner}/{repo}/pulls/42"), [gateway]);
}

#[test]
fn a_gateway_for_another_owner_leaves_a_passthrough_read_to_the_reader() {
    let sb = Sandbox::new();
    let (base, _) = sb.publish_gateway("other");
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    let env = [
        ("LOOM_GH_GATEWAY_DIR", base.as_path()),
        ("LOOM_GH_READER_ROOT", ws.as_path()),
    ];

    ok(&sb.gh(DIFF, &env));
    assert_eq!(sb.dirs_for("pr diff"), [reader]);
}

#[test]
fn a_reader_fault_sheds_the_read_and_never_uses_the_writer() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    let env = [
        ("LOOM_GH_READER_ROOT", ws.as_path()),
        ("STUB_FAIL_DIR", reader.as_path()),
    ];

    let diff = sb.gh(DIFF, &env);
    shed(&diff);
    assert_eq!(sb.dirs_for("pr diff"), std::slice::from_ref(&reader));
    assert!(!sb.p("tmp/xdg-cache/loom-gateway-outages").exists());
}

#[test]
fn a_readers_own_refusal_sheds_the_read_and_never_uses_the_writer() {
    for msg in [
        "HTTP 404: Not Found (https://api.github.com/repos/acme/widget/pulls/42)",
        "HTTP 403: Resource not accessible by integration",
        "HTTP 403: API rate limit exceeded for installation ID 70.",
        "HTTP 401: Bad credentials",
    ] {
        let sb = Sandbox::new();
        let reader = sb.publish_reader("acme");
        let ws = sb.p("ws");
        let env = [
            ("LOOM_GH_READER_ROOT", ws.as_path()),
            ("STUB_FAIL_DIR", reader.as_path()),
            ("STUB_FAIL_MSG", Path::new(msg)),
        ];

        let diff = sb.gh(DIFF, &env);
        shed(&diff);
        assert_eq!(sb.dirs_for("pr diff"), std::slice::from_ref(&reader), "{msg}");
    }
}

#[test]
fn a_gateway_credential_refusal_sheds_or_uses_the_next_reader() {
    let sb = Sandbox::new();
    let (base, gateway) = sb.publish_gateway("acme");
    let mut env = vec![
        ("LOOM_GH_GATEWAY_DIR", base.as_path()),
        ("STUB_FAIL_DIR", gateway.as_path()),
        ("STUB_FAIL_MSG", Path::new("gh: Bad credentials (HTTP 401)")),
    ];
    let refused = sb.gh(DIFF, &env);
    shed(&refused);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("(loom-shed)"));
    assert_eq!(sb.dirs_for("pr diff"), std::slice::from_ref(&gateway));
    assert!(!sb.p("tmp/xdg-cache/loom-gateway-outages").exists());

    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    env.push(("LOOM_GH_READER_ROOT", &ws));
    let retried = sb.gh(DIFF, &env);
    ok(&retried);
    assert_eq!(retried.stdout, b"ok\n");
    assert!(!String::from_utf8_lossy(&retried.stderr).contains("Bad credentials"));
    assert_eq!(sb.dirs_for("pr diff"), [gateway.clone(), gateway, reader]);
}

#[test]
fn a_gateway_validation_error_is_returned_to_the_caller() {
    let sb = Sandbox::new();
    let (base, gateway) = sb.publish_gateway("acme");
    let message = "gh: Validation failed (HTTP 422)";
    let answer = sb.gh(
        DIFF,
        &[
            ("LOOM_GH_GATEWAY_DIR", &base),
            ("STUB_FAIL_DIR", &gateway),
            ("STUB_FAIL_MSG", Path::new(message)),
        ],
    );
    assert_eq!(answer.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&answer.stderr).trim(), message);
    assert_eq!(sb.dirs_for("pr diff"), [gateway]);
}

#[test]
fn a_passthrough_read_skips_a_reader_directory_others_can_write_and_sheds() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    std::fs::set_permissions(&reader, std::fs::Permissions::from_mode(0o770)).unwrap();
    let ws = sb.p("ws");

    shed(&sb.gh(DIFF, &[("LOOM_GH_READER_ROOT", ws.as_path())]));
    assert!(sb.dirs_for("pr diff").is_empty(), "no read was sent");
}

#[test]
fn a_reader_directory_others_can_write_is_not_used() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    std::fs::set_permissions(&reader, std::fs::Permissions::from_mode(0o770)).unwrap();
    let ws = sb.p("ws");

    ok(&sb.gh(VIEW, &[("LOOM_GH_READER_ROOT", ws.as_path())]));
    assert_eq!(sb.dirs_for("api --include repos/acme/widget/issues/42"), [sb.p("writer")]);
}

#[test]
fn without_either_variable_reads_stay_on_the_writer() {
    let sb = Sandbox::new();
    sb.publish_gateway("acme");
    sb.publish_reader("acme");

    ok(&sb.gh(VIEW, &[]));
    assert_eq!(sb.dirs_for("api --include repos/acme/widget/issues/42"), [sb.p("writer")]);
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;

/// The duplicate checker invokes the forge CLI, including on hosts where
/// the executable selected by LOOM_GH_BIN is gh itself, without a front.
#[test]
fn forge_listings_use_the_read_pool_and_shed_when_it_cannot_answer() {
    for (entity, state) in [("issue", "open"), ("pr", "merged")] {
        let sb = Sandbox::new();
        let (base, profile) = sb.publish_gateway("acme");
        let repo = Path::new("acme/widget");
        let args = [
            "forge",
            entity,
            "list",
            "--state",
            state,
            "--json",
            "number,title,body",
        ];
        let prefix = format!("{entity} list");
        let env = [("LOOM_GH_GATEWAY_DIR", base.as_path()), ("GH_REPO", repo)];
        let out = sb.cli(&args, &env);
        ok(&out);
        assert_eq!(out.stdout, b"ok\n");
        assert_eq!(sb.dirs_for(&prefix), std::slice::from_ref(&profile));

        let mut failing = env.to_vec();
        failing.push(("STUB_FAIL_DIR", &profile));
        failing.push(("STUB_FAIL_MSG", Path::new("gh: Bad credentials (HTTP 401)")));
        assert_eq!(sb.cli(&args, &failing).status.code(), Some(75));
        assert_eq!(sb.dirs_for(&prefix), [profile.clone(), profile.clone()]);

        let reader = sb.publish_reader("acme");
        let ws = sb.p("ws");
        failing.push(("LOOM_GH_READER_ROOT", &ws));
        ok(&sb.cli(&args, &failing));
        assert_eq!(sb.dirs_for(&prefix).last(), Some(&reader));
        assert!(!sb.dirs_for(&prefix).contains(&sb.p("writer")));
    }
}

#[test]
fn forge_mutations_and_credential_specific_checks_keep_the_session_identity() {
    let sb = Sandbox::new();
    // The real write-scope preflight checks the managed origin and asks
    // for this credential's permissions before the mock comment may run.
    ok(&Command::new("git")
        .args(["init", "-q"])
        .current_dir(sb.p("work"))
        .output()
        .unwrap());
    ok(&Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widget.git",
        ])
        .current_dir(sb.p("work"))
        .output()
        .unwrap());
    std::fs::create_dir(sb.p("work/.loom")).unwrap();
    let cache = sb.p("tmp/write-scope");
    let (base, _) = sb.publish_gateway("acme");
    let env = [
        ("LOOM_GH_GATEWAY_DIR", base.as_path()),
        ("LOOM_WRITE_SCOPE_CACHE_DIR", cache.as_path()),
        ("GH_REPO", Path::new("acme/widget")),
    ];
    for args in [
        &["issue", "comment", "42", "--body", "fixture"][..],
        &["auth", "status"],
        &["issue", "list", "--assignee", "@me"],
        &["pr", "list", "--json", "viewerCanUpdate"],
    ] {
        ok(&sb.cli(&[&["forge"], args].concat(), &env));
        assert_eq!(sb.dirs_for(&args.join(" ")), [sb.p("writer")]);
    }
    ok(&sb.gh(&["issue", "list", "--assignee", "@me"], &env));
    assert_eq!(sb.dirs_for("issue list --assignee @me"), [sb.p("writer"), sb.p("writer")]);
    ok(&sb.gh(&["api", "rate_limit"], &env));
    assert_eq!(sb.dirs_for("api rate_limit"), [sb.p("writer")]);
}

/// #12389: a `loom-daemon` subcommand an agent session runs (here `forge
/// wait-checks`, the Judge's and Doctor's CI wait) reads through the gateway,
/// then the reader pool, the daemon exported to the session. Before, it was
/// neither the daemon nor the front, so every read it made went to the
/// writer.
const WAIT: &[&str] = &[
    "forge",
    "wait-checks",
    "42",
    "--repo",
    "acme/widget",
    "--timeout",
    "0",
];

#[test]
fn a_cli_subcommand_in_a_gateway_session_reads_through_the_gateway() {
    let sb = Sandbox::new();
    let (base, profile) = sb.publish_gateway("acme");
    let _ = sb.cli(WAIT, &[("LOOM_GH_GATEWAY_DIR", base.as_path())]);
    let dirs = sb.dirs_with("repos/acme/widget/pulls/42");
    assert!(!dirs.is_empty(), "the PR read was never sent");
    assert!(dirs.iter().all(|d| *d == profile), "{dirs:?}");
}

#[test]
fn a_cli_subcommand_with_no_gateway_reads_on_a_reader() {
    let sb = Sandbox::new();
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    let _ = sb.cli(WAIT, &[("LOOM_GH_READER_ROOT", ws.as_path())]);
    let dirs = sb.dirs_with("repos/acme/widget/pulls/42");
    assert!(!dirs.is_empty(), "the PR read was never sent");
    assert!(dirs.iter().all(|d| *d == reader), "{dirs:?}");
}

#[test]
fn a_cli_subcommand_without_either_variable_reads_on_the_writer() {
    let sb = Sandbox::new();
    let _ = sb.cli(WAIT, &[]);
    let dirs = sb.dirs_with("repos/acme/widget/pulls/42");
    assert!(!dirs.is_empty(), "the PR read was never sent");
    assert!(dirs.iter().all(|d| *d == sb.p("writer")), "{dirs:?}");
}

/// #12394: a CLI subcommand with a read route adopted never reads on the
/// writer. With its gateway failing and no reader behind it, the read is
/// shed and the command reports no answer.
#[test]
fn a_cli_subcommand_whose_gateway_fails_sheds_instead_of_using_the_writer() {
    let sb = Sandbox::new();
    let (base, profile) = sb.publish_gateway("acme");
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _ = sb.cli(
        WAIT,
        &[
            ("LOOM_GH_GATEWAY_DIR", base.as_path()),
            ("STUB_FAIL_DIR", profile.as_path()),
        ],
    );
    // A new front shares the CLI's hold even on the read-only publication.
    let next = sb.gh(DIFF, &[("LOOM_GH_GATEWAY_DIR", base.as_path())]);
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    shed(&next);
    assert!(sb.dirs_for("pr diff").is_empty());
    let dirs = sb.dirs_with("repos/acme/widget/pulls/42");
    assert!(!dirs.is_empty(), "the gateway was tried");
    assert!(!dirs.contains(&sb.p("writer")), "the writer was used: {dirs:?}");
}

/// #17514 (2AMLogic/2am#4815 removes the host-held reader keys): a host
/// with a gateway and no reader App. During a recorded gateway outage no
/// profile is live and nothing else can serve a read, so every chain sheds
/// it — the facade's conditional read, the front's classified passthrough, a
/// CLI subcommand's read — and none runs it on the session's credential.
/// Both as the daemon launches a session (its reader root exported, holding
/// no reader) and without that variable: before, the outage un-adopted the
/// base and the host read as "no pool at all", the one case that reads on
/// the writer.
#[test]
fn on_a_gateway_only_host_a_recorded_outage_sheds_reads_never_using_the_writer() {
    for with_reader_root in [false, true] {
        let sb = Sandbox::new();
        let ws = sb.p("ws");
        let reader_root = with_reader_root.then_some(("LOOM_GH_READER_ROOT", ws.as_path()));
        let (base, _) = sb.publish_gateway("acme");
        std::fs::write(
            sb.p("ws/.loom/config.json"),
            r#"{"forge": {"identities": {"readers": []}}}"#,
        )
        .unwrap();
        let soon = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        private_file(&base.join("outage-until"), &soon.to_string());
        let env: Vec<(&str, &Path)> = [Some(("LOOM_GH_GATEWAY_DIR", base.as_path())), reader_root]
            .into_iter()
            .flatten()
            .collect();
        let tag = format!("reader root {reader_root:?}");

        for host in ["github.com", "GitHub.com"] {
            let mut env = env.clone();
            env.push(("GH_HOST", Path::new(host)));
            shed(&sb.gh(VIEW, &env));
            shed(&sb.gh(DIFF, &env));
        }
        assert!(
            sb.dirs_for("api --include repos/acme/widget/issues/42")
                .is_empty(),
            "{tag}: a conditional read was sent: {:?}",
            sb.dirs_for("api --include")
        );
        assert!(sb.dirs_for("pr diff").is_empty(), "{tag}: a passthrough was sent");

        // A CLI subcommand an agent session runs.
        let _ = sb.cli(WAIT, &env);
        let dirs = sb.dirs_with("repos/acme/widget/pulls/42");
        assert!(!dirs.contains(&sb.p("writer")), "{tag}: the writer was used: {dirs:?}");

        let mut enterprise = env.clone();
        enterprise.push(("GH_HOST", Path::new("enterprise.example")));
        ok(&sb.gh(VIEW, &enterprise));
        ok(&sb.gh(DIFF, &enterprise));
        assert_eq!(sb.dirs_for("issue view"), [sb.p("writer")], "{tag}");
        assert_eq!(sb.dirs_for("pr diff"), [sb.p("writer")], "{tag}");

        // A write is unaffected: the session's credential.
        ok(&sb.gh(COMMENT, &env));
        assert_eq!(sb.dirs_for("issue comment"), [sb.p("writer")], "{tag}");
    }
}

/// The owner policy survives a failed key lookup which removed the profile.
/// Fresh front and CLI processes still shed, even when no profile can serve
/// the configured owner. Explicit removal of the base restores direct reads.
#[test]
fn a_missing_configured_gateway_profile_sheds_front_and_cli_reads() {
    let sb = Sandbox::new();
    let (base, profile) = sb.publish_gateway("acme");
    private_file(&base.join(".configured-owners"), "acme");
    std::fs::remove_dir_all(profile).unwrap();
    let env = [("LOOM_GH_GATEWAY_DIR", base.as_path())];

    shed(&sb.gh(VIEW, &env));
    shed(&sb.gh(DIFF, &env));
    let _ = sb.cli(WAIT, &env);
    assert!(sb.dirs_for("api --include").is_empty(), "a read was sent");
    assert!(sb.dirs_for("pr diff").is_empty(), "a passthrough was sent");
    assert!(sb.dirs_with("repos/acme/widget/pulls/42").is_empty(), "a CLI read was sent");

    std::fs::remove_dir_all(&base).unwrap();
    ok(&sb.gh(VIEW, &env));
    assert_eq!(sb.dirs_for("api --include repos/acme/widget/issues/42"), [sb.p("writer")]);
}

/// #18048: read-only `gh api graphql` queries route through `github-proxy`
/// (gateway) -> reader App -> shed (`EX_TEMPFAIL`), never falling back to the
/// writer; mutations, `viewer` queries, and cross-org queries stay on the
/// writer.
#[test]
fn read_only_graphql_queries_route_through_gateway_then_reader_and_never_writer() {
    let sb = Sandbox::new();
    let (base, gateway) = sb.publish_gateway("acme");
    let query = [
        "api",
        "graphql",
        "-F",
        "owner=acme",
        "-F",
        "repo=widget",
        "-f",
        "query=query($owner:String!,$repo:String!){repository(owner:$owner,name:$repo){pullRequest(number:42){mergeStateStatus}}}",
    ];
    let mut env = vec![("LOOM_GH_GATEWAY_DIR", base.as_path())];

    // 1. Live gateway serves the GraphQL read.
    ok(&sb.gh(&query, &env));
    assert_eq!(sb.dirs_for("api graphql"), std::slice::from_ref(&gateway));

    // 2. Gateway fails, no reader published -> shed (exit 75), never sent on writer.
    env.extend([
        ("STUB_FAIL_DIR", gateway.as_path()),
        ("STUB_FAIL_MSG", Path::new("gh: Bad credentials (HTTP 401)")),
    ]);
    shed(&sb.gh(&query, &env));
    assert_eq!(sb.dirs_for("api graphql"), [gateway.clone(), gateway.clone()]);

    // 3. Reader published -> reader serves the GraphQL read after gateway refusal.
    let reader = sb.publish_reader("acme");
    let ws = sb.p("ws");
    env.push(("LOOM_GH_READER_ROOT", &ws));
    ok(&sb.gh(&query, &env));
    assert_eq!(sb.dirs_for("api graphql"), [gateway.clone(), gateway.clone(), gateway, reader]);

    // 4. Mutation, `viewer` query, and cross-org disagreement keep the session writer.
    let clean_env = [
        ("LOOM_GH_GATEWAY_DIR", base.as_path()),
        ("GH_REPO", Path::new("acme/widget")),
    ];
    let mutation = [
        "api",
        "graphql",
        "-f",
        "query=mutation { addComment(input: {subjectId: \"1\", body: \"hi\"}) { clientMutationId } }",
    ];
    let viewer = ["api", "graphql", "-f", "query=query { viewer { login } }"];
    let cross_org = [
        "api",
        "graphql",
        "-F",
        "owner=other-org",
        "-F",
        "repo=other",
        "-f",
        "query=query($owner:String!,$repo:String!){repository(owner:$owner,name:$repo){id}}",
    ];
    for direct in [&mutation[..], &viewer[..], &cross_org[..]] {
        ok(&sb.gh(direct, &clean_env));
        assert_eq!(
            sb.dirs_for("api graphql").last(),
            Some(&sb.p("writer")),
            "{direct:?} must stay on writer"
        );
    }
}
