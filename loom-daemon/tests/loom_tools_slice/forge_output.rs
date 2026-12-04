//! Process-boundary checks for role-attempt attribution through the shared forge dispatcher.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use super::traced_attempt::run_in_attempt;
use super::{base, managed_checkout, recording_gh_allowed, run, TOOLS};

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
fn create_preserves_stdin_and_removes_the_staged_body_on_both_exits() {
    for entity in ["issue", "pr"] {
        for status in [0, 1] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path();
            let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
            let bin = with_gh_stub(
                home,
                r#"
if [ "$2" = create ]; then
    test "$3" = --body-file
    printf '%s' "$4" > "$HOME/staged-path"
    cat "$4" > "$HOME/body"
    exit "$CREATE_STATUS"
fi"#,
            );
            let mut cmd = forge(home, &repo, &bin);
            cmd.args([entity, "create", "--body-file", "-"])
                .env("CREATE_STATUS", status.to_string());
            let body = " first line\r\n\0second λ line\n\n";
            let out = run(cmd, Some(body));
            assert_eq!(out.status.code(), Some(status), "{entity} create: {out:?}");
            assert_eq!(fs::read(home.join("body")).unwrap(), body.as_bytes());
            let staged = fs::read_to_string(home.join("staged-path")).unwrap();
            assert!(!Path::new(&staged).exists(), "{entity} create left {staged} on exit {status}");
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
    printf '%s\n' "$@" > "$HOME/lookup"
    echo 42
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
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(out.status.success(), "{out:?}");
        let words = fs::read_to_string(&lookup).unwrap();
        let mut expected = vec!["pr", "view", "--repo", "acme/widgets"];
        if !selector.is_empty() {
            expected.push(selector);
        }
        expected.extend(["--json", "number", "--jq", ".number"]);
        assert_eq!(words.lines().collect::<Vec<_>>(), expected);
        assert_eq!(attrs.get(key).map(String::as_str), Some(value));
        fs::remove_file(&lookup).unwrap();
    }
}

#[test]
fn patch_created_credits_only_the_attempt_whose_footer_patch_succeeds() {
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
        assert_eq!(attrs.get(key).map(String::as_str), Some("7"));
    }
}
