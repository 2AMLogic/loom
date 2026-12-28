//! Corpus: the `loom:gh-pr-merge-redirect` rule of `guard-loom-workflow.sh`
//! answered by the shared command lexer (#12236, slice 1 of #11113). Each case
//! is the exact `PreToolUse` stdin the real shipped hook receives, run against
//! this build's `loom-daemon command-analysis gh-pr-merge`. The #8861 class —
//! the phrase quoted inside a heredoc or string — must be allowed; a command
//! that would really execute it must still be denied, and so must any input the
//! daemon cannot answer for.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const HOOK: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks/guard-loom-workflow.sh");
const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const TAG: &str = "loom:gh-pr-merge-redirect";
/// The bracket label of the #17950 denial for an unmanaged target.
const UNMANAGED: &str = "BLOCKED [gh-pr-merge-unmanaged]";
const UNMANAGED_TAG: &str = "loom:gh-pr-merge-unmanaged";

/// Commands that merely MENTION the phrase.
const ALLOWED: &[(&str, &str)] = &[
    ("heredoc to cat", "cat <<'EOF'\nnever run gh pr merge 12 by hand\nEOF"),
    ("unquoted-delimiter heredoc to cat", "cat <<EOF\ngh pr merge 12 is blocked\nEOF"),
    (
        "dash heredoc with tab-indented terminator",
        "cat <<-EOF\n\tgh pr merge 12\n\tEOF",
    ),
    (
        "commit message heredoc",
        "git commit -m \"$(cat <<'EOF'\nfix: document gh pr merge redirect\nEOF\n)\"",
    ),
    ("two heredocs on one line", "cat <<A <<B\ngh pr merge 1\nA\ngh pr merge 2\nB"),
    ("double-quoted argument", "echo \"use gh pr merge 12\""),
    ("single-quoted argument", "echo 'gh pr merge 12'"),
    ("comment body flag", "gh pr comment 12 --body 'do not gh pr merge this'"),
    ("after a comment", "ls # gh pr merge 12"),
    ("other gh pr verb", "gh pr view 12 --comments"),
    ("merge-pr.sh", "./.loom/scripts/merge-pr.sh 12"),
    ("gh pr list searching for merged", "gh pr list --search 'merge'"),
    // #15525: text that is only carried, never handed to an interpreter.
    ("echo piped into cat", "echo \"gh pr merge 12\" | cat"),
    ("variable echoed", "X=\"gh pr merge 12\"; echo \"$X\""),
    (
        "loop item used only as a search query",
        "for q in alpha \"gh pr merge redirect\"; do\n  gh issue list --search \"$q\"\ndone",
    ),
    (
        "unquoted commit-message heredoc with no substitution",
        "git commit -F - <<EOF\ngh pr merge 12\nEOF",
    ),
];

/// Commands that would execute it, however they are dressed.
const DENIED: &[(&str, &str)] = &[
    ("plain", "gh pr merge 12"),
    ("with flags", "gh pr merge 12 --squash --delete-branch"),
    ("repo flag first", "gh -R o/r pr merge 12"),
    ("and-chained", "cd /tmp && gh pr merge 12"),
    ("semicolon-chained", "echo hi; gh pr merge 12"),
    ("piped", "echo y | gh pr merge 12"),
    ("bash -c payload", "bash -c 'gh pr merge 12'"),
    ("sh -ec payload", "sh -ec \"gh pr merge 12\""),
    ("eval payload", "eval \"gh pr merge 12\""),
    ("command substitution", "echo $(gh pr merge 12)"),
    ("backticks", "echo `gh pr merge 12`"),
    ("nested bash -c in $( )", "echo $(bash -c 'gh pr merge 12')"),
    ("env wrapper", "env GH_TOKEN=x gh pr merge 12"),
    ("sudo wrapper", "sudo -u bob gh pr merge 12"),
    ("xargs wrapper", "echo 12 | xargs gh pr merge"),
    ("heredoc fed to a shell", "bash <<'EOF'\ngh pr merge 12\nEOF"),
    // #15525: the line is ASSEMBLED, then handed to an interpreter.
    ("echo piped into bash", "echo \"gh pr merge 12\" | bash"),
    ("jq literal piped into sh", "jq -n -r '\"gh pr merge 12\"' | sh"),
    ("eval of $(echo …)", "eval \"$(echo \"gh pr merge 12\")\""),
    (
        "eval of a heredoc captured by $( )",
        "eval \"$(cat <<'EOF'\ngh pr merge 12\nEOF\n)\"",
    ),
    (
        "heredoc-assigned variable as the command word",
        "X=\"$(cat <<'EOF'\ngh pr merge 12\nEOF\n)\"; $X",
    ),
    ("for-loop item eval'd", "for q in \"gh pr merge 12\"; do eval \"$q\"; done"),
    (
        "live $( ) in an unquoted heredoc body",
        "gh pr comment 5 --body \"$(cat <<EOF\nsee $(gh pr merge 12)\nEOF\n)\"",
    ),
    (
        "case pattern inside the substitution",
        "eval \"$( case x in x) :;; esac; echo \"gh pr merge 12\" )\"",
    ),
    (
        "unterminated commit-message heredoc",
        "git commit -F - <<'EOF'\ngh pr merge 12 and the heredoc never closes",
    ),
    (
        "heredoc written to a file (#7773)",
        "cat > /tmp/x.sh <<'EOF'\ngh pr merge 12\nEOF\nbash /tmp/x.sh",
    ),
    ("live merge after a heredoc", "cat <<'EOF'\nhello\nEOF\ngh pr merge 12"),
    ("unterminated heredoc fed to a shell", "bash <<EOF\ngh pr merge 12"),
    ("quote-escaped word", "gh pr 'merge' 12"),
    ("live merge after an arithmetic shift", "(( x = 1 << 3 ))\ngh pr merge 12"),
    ("live merge after a shift-assign", "(( n <<= 1 ))\ngh pr merge 12"),
];

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    /// A Loom session repo (`o/s`, with `.loom`) and, beside it, an
    /// unmanaged repository (`someone/other`, no `.loom`). The workspace
    /// registry lists the session repo, as a host with Loom installed does;
    /// with no registered workspace at all every checkout counts as managed
    /// (`is_managed`'s fallback), which is not the shape being tested.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let fx = Self { root };
        fx.git_repo(&fx.repo(), "o/s", ".loom");
        fx.git_repo(&fx.other(), "someone/other", "");
        let registry = fx.root.path().join("workspaces.json");
        std::fs::write(
            &registry,
            format!(
                "{{\"version\":1,\"workspaces\":[{{\"root\":\"{}\",\"weight\":1}}]}}",
                fx.repo().display()
            ),
        )
        .unwrap();
        fx
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    /// The unmanaged repository.
    fn other(&self) -> PathBuf {
        self.root.path().join("other")
    }

    /// `at` is a git checkout whose `origin` is `nwo`; with a `marker` it
    /// also has that directory (`.loom` makes it a Loom checkout).
    fn git_repo(&self, at: &Path, nwo: &str, marker: &str) {
        std::fs::create_dir_all(at).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(at)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["-C", &at.to_string_lossy(), "remote", "add", "origin"])
            .arg(format!("https://github.com/{nwo}.git"))
            .status()
            .unwrap()
            .success());
        if !marker.is_empty() {
            std::fs::create_dir_all(at.join(marker)).unwrap();
        }
    }

    /// Run the real hook on `command` with `bin` as the daemon; returns the
    /// decision and the whole hook stdout.
    fn run(&self, command: &str, bin: &str) -> (String, String) {
        self.run_with(&self.repo(), command, bin, None)
    }

    /// Run the hook from `cwd`, writing the guard decision log to `log` when given.
    fn run_with(
        &self,
        cwd: &Path,
        command: &str,
        bin: &str,
        log: Option<&Path>,
    ) -> (String, String) {
        self.run_env(cwd, command, bin, log, &[])
    }

    /// [`Self::run_with`], with `env` added to the hook's environment.
    fn run_env(
        &self,
        cwd: &Path,
        command: &str,
        bin: &str,
        log: Option<&Path>,
        env: &[(&str, &str)],
    ) -> (String, String) {
        let input = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": cwd});
        let mut hook = Command::new("bash");
        hook.arg(Path::new(HOOK))
            .current_dir(cwd)
            .env("LOOM_DAEMON_SELF_BIN", bin)
            .env("HOME", self.root.path())
            .env("LOOM_WORKSPACES_PATH", self.root.path().join("workspaces.json"))
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env_remove("LOOM_ROLE")
            .env_remove("LOOM_WORKTREE_PATH")
            .env_remove("GH_REPO")
            .env_remove("CDPATH")
            .envs(env.iter().copied());
        match log {
            Some(path) => hook
                .env("LOOM_GUARD_DECISION_LOG", "1")
                .env("LOOM_GUARD_DECISION_LOG_FILE", path),
            None => hook.env("LOOM_GUARD_DECISION_LOG", "0"),
        };
        let mut child = hook
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook must always exit 0");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text.trim().is_empty() {
            return ("allow".into(), text);
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let decision = v["hookSpecificOutput"]["permissionDecision"]
            .as_str()
            .unwrap_or("malformed")
            .to_string();
        (decision, text)
    }

    /// True when the merge-redirect rule (not some other rule) denied: by the
    /// usual redirect, or (#17950) by naming an unmanaged target.
    fn merge_denied(&self, command: &str, bin: &str) -> bool {
        let (decision, text) = self.run(command, bin);
        decision == "deny" && (text.contains("merge-pr.sh") || text.contains(UNMANAGED))
    }

    /// True when the hook denied `command` with the usual `merge-pr.sh`
    /// redirect and nothing about an unmanaged target.
    fn redirected(&self, command: &str) -> bool {
        let (decision, text) = self.run(command, BIN);
        decision == "deny" && text.contains("merge-pr.sh") && !text.contains("unmanaged")
    }

    /// True when the hook denied `command` as a merge aimed at an unmanaged
    /// repository, naming `nwo` and recommending no script.
    fn unmanaged(&self, command: &str, nwo: &str) -> bool {
        let (decision, text) = self.run(command, BIN);
        decision == "deny"
            && text.contains(UNMANAGED)
            && text.contains(nwo)
            && text.contains("ask the operator")
            && !text.contains("merge-pr.sh")
    }

    /// The rule tag of the decision the hook logged for `command` (empty when
    /// it logged none).
    fn decision_tag(&self, command: &str, bin: &str) -> String {
        let log = self.root.path().join("guard-decisions.log");
        let _ = self.run_with(&self.repo(), command, bin, Some(&log));
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        text.trim()
            .lines()
            .next_back()
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .and_then(|v| v["pattern"].as_str().map(str::to_string))
            .unwrap_or_default()
    }
}

#[test]
fn mention_of_the_phrase_is_allowed() {
    let fx = Fixture::new();
    for (name, cmd) in ALLOWED {
        assert!(!fx.merge_denied(cmd, BIN), "{name}: a mention must not trip {TAG}: {cmd:?}");
    }
}

#[test]
fn live_merge_is_denied() {
    let fx = Fixture::new();
    for (name, cmd) in DENIED {
        assert!(fx.merge_denied(cmd, BIN), "{name}: a live merge must still trip {TAG}: {cmd:?}");
    }
}

#[test]
fn unanswered_daemon_fails_closed() {
    let fx = Fixture::new();
    // A binary that does not exist, and one that answers with an unexpected code.
    for bin in [
        "/nonexistent/loom-daemon",
        "/bin/false-not-here",
        "/usr/bin/env",
    ] {
        assert!(
            fx.merge_denied("gh pr merge 12", bin),
            "no usable answer from {bin}: a plain merge must be denied"
        );
        assert!(
            !fx.merge_denied("ls -la", bin),
            "no usable answer from {bin}: an unrelated command must pass"
        );
    }
}

/// A command with no merge anywhere that outruns the lexer's per-query scan
/// budget (#15525): more distinct eval'd loop items than the budget pays for,
/// `first_item` in front of them. Kept well under Linux's 128 KiB per-argument
/// limit, since the hook hands it to the daemon as one `--command` value (past
/// that the exec itself fails and the hook takes the shell fallback instead).
fn budget_exhausting_command(first_item: &str) -> String {
    let items: Vec<String> = (0..20_500).map(|n| format!("{n:x}")).collect();
    let cmd = format!("for q in {first_item} {}; do eval \"$q\"; done", items.join(" "));
    assert!(cmd.len() < 120_000, "fixture outgrew the argv headroom: {} bytes", cmd.len());
    cmd
}

#[test]
fn budget_exhaustion_is_denied_with_its_own_reason() {
    // #15570: an analysis the lexer cannot finish is still a denial, but
    // nothing in the command is a merge, so merge-pr.sh is no remedy for it.
    let fx = Fixture::new();
    let cmd = budget_exhausting_command("");
    let (decision, text) = fx.run(&cmd, BIN);
    assert_eq!(decision, "deny", "fail closed on an unfinished analysis: {text}");
    assert!(text.contains("budget"), "the reason must name the budget: {text}");
    assert!(!text.contains("merge-pr.sh"), "no merge here, so no redirect: {text}");
    assert_eq!(fx.decision_tag(&cmd, BIN), TAG, "same rule, its own reason");
}

#[test]
fn a_found_merge_keeps_the_redirect_over_budget_exhaustion() {
    // A real merge found before the budget runs out: merge-pr.sh IS the remedy.
    let fx = Fixture::new();
    for cmd in [
        format!("gh pr merge 12; {}", budget_exhausting_command("")),
        budget_exhausting_command("\"gh pr merge 12\""),
    ] {
        assert!(fx.merge_denied(&cmd, BIN), "a real merge must stay a merge redirect");
    }
    // Even one aimed at an unmanaged repository: the unread rest may not be.
    let cmd = format!("gh pr merge 12 -R someone/other; {}", budget_exhausting_command(""));
    assert!(fx.redirected(&cmd), "an unfinished analysis names no target");
}

// #17950: merge-pr.sh refuses a repository this installation does not manage
// under the same write scope, so for such a merge the redirect sends the
// agent to a tool that always says no. The hook then says that instead.

#[test]
fn a_merge_aimed_at_an_unmanaged_repository_is_named_not_redirected() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    for cmd in [
        format!("cd {other} && gh pr merge 12"),
        format!("cd {other}; gh pr merge 12 --squash"),
        format!("( cd {other} && gh pr merge 12 )"),
        "gh pr merge 12 --repo someone/other".to_string(),
        "gh pr merge 12 -R someone/other".to_string(),
        "gh pr merge 12 --repo=someone/other".to_string(),
        "gh -R someone/other pr merge 12".to_string(),
        format!("bash -c 'cd {other} && gh pr merge 12'"),
        // The merge runs only after a `cd` that surely ran.
        format!("make && cd {other} && gh pr merge 12"),
        format!("cd {other} 2>/dev/null && gh pr merge 12"),
    ] {
        assert!(fx.unmanaged(&cmd, "someone/other"), "{cmd:?}: must name the target");
    }
    // The message says where the aim came from.
    let (_, text) = fx.run(&format!("cd {other} && gh pr merge 12"), BIN);
    assert!(text.contains(&format!("from {other}")), "{text}");
    let (_, text) = fx.run("gh pr merge 12 --repo someone/other", BIN);
    assert!(text.contains("--repo someone/other"), "{text}");
}

#[test]
fn a_merge_aimed_at_a_managed_repository_keeps_the_redirect() {
    let fx = Fixture::new();
    let repo = fx.repo().display().to_string();
    let other = fx.other().display().to_string();
    for cmd in [
        "gh pr merge 12".to_string(),
        "gh pr merge 12 --squash --delete-branch".to_string(),
        format!("cd {repo} && gh pr merge 12"),
        format!("cd {repo}/ && gh pr merge 12"),
        // A subshell's cd does not outlive it; the merge is the session's own.
        format!("( cd {other} && make ); gh pr merge 12"),
        // So does a pipeline stage's.
        format!("cd {other} | cat; gh pr merge 12"),
        "gh pr merge 12 --repo o/s".to_string(),
        "gh pr merge 12 -Ro/s".to_string(),
        "gh -R o/s pr merge 12".to_string(),
        "sudo gh pr merge 12".to_string(),
    ] {
        assert!(fx.redirected(&cmd), "{cmd:?}: a managed target keeps today's denial");
    }
}

#[test]
fn a_pr_url_does_not_inherit_the_checkout_or_repo_flag() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    let url = "https://github.com/o/s/pull/12";
    for cmd in [
        format!("cd {other} && gh pr merge {url}"),
        format!("gh pr merge -R someone/other {url}"),
        format!("cd {other} && gh pr merge -- {url}"),
    ] {
        assert!(fx.redirected(&cmd), "{cmd:?}: the URL selects the managed repository");
    }
}

#[test]
fn merge_option_values_and_operands_are_not_repo_flags() {
    let fx = Fixture::new();
    for cmd in [
        "gh pr merge 12 --body '--repo=someone/other'",
        "gh pr merge -sb '-Rsomeone/other' 12",
        "gh pr merge -- --repo=someone/other",
    ] {
        assert!(fx.redirected(cmd), "{cmd:?}: the merge is aimed at the session repository");
    }
    assert!(fx.unmanaged("gh pr merge --body '-Ro/s' 12 -R someone/other", "someone/other"));
    assert!(fx.unmanaged("gh pr merge -sb '-Ro/s' -R someone/other -- 12", "someone/other"));
    assert!(fx.unmanaged(
        "gh pr merge -R someone/other --subject=https://github.com/o/s/pull/12 12 2>/dev/null",
        "someone/other"
    ));
}

#[test]
fn a_background_list_does_not_change_the_foreground_merge_directory() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    for cmd in [
        format!("cd {other} && make & wait; gh pr merge 12"),
        format!("cd {other} || make & wait; gh pr merge 12"),
        format!("cd {other} && make | cat & wait; gh pr merge 12"),
        format!("cd {other} && (make) & wait; gh pr merge 12"),
        format!("{{ cd {other}; }} && make & wait; gh pr merge 12"),
        format!("cd {other} && (( 1 )) & wait; gh pr merge 12"),
        format!("cd {other} 2>&1 && make & wait; gh pr merge 12"),
        format!("cd {other} &>/dev/null && make & wait; gh pr merge 12"),
    ] {
        assert!(fx.redirected(&cmd), "{cmd:?}: the foreground directory stays managed");
    }
    let cmd = format!("cd {other} && gh pr merge 12 & wait");
    assert!(fx.unmanaged(&cmd, "someone/other"));
    let repo = fx.repo().display().to_string();
    let cmd = format!("cd {other}; cd {repo} && make & wait; gh pr merge 12");
    assert!(fx.unmanaged(&cmd, "someone/other"));
}

#[test]
fn a_subdirectory_uses_the_enclosing_checkout_for_membership() {
    let fx = Fixture::new();
    let managed = fx.root.path().join("unregistered");
    fx.git_repo(&managed, "o/unregistered", ".loom");
    let managed_subdir = managed.join("src");
    let other_subdir = fx.other().join("src");
    for dir in [&managed_subdir, &other_subdir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [&managed, &managed_subdir] {
        let cmd = format!("cd {} && gh pr merge 12", dir.display());
        assert!(fx.redirected(&cmd), "{cmd:?}: the checkout carries its own .loom");
        for flag in ["--repo o/unregistered", "-R o/unregistered"] {
            let spelled = format!("{cmd} {flag}");
            assert!(fx.redirected(&spelled), "{spelled:?}: spelling the origin changes nothing");
        }
        let (decision, text) = fx.run_with(dir, "gh pr merge 12", BIN, None);
        assert_eq!(decision, "deny", "{text}");
        assert!(text.contains("merge-pr.sh") && !text.contains(UNMANAGED), "{text}");
    }
    let cmd = format!("cd {} && gh pr merge 12", other_subdir.display());
    assert!(fx.unmanaged(&cmd, "someone/other"));
}

/// The denial is the ordinary redirect, not the unmanaged message.
fn assert_redirect(fx: &Fixture, cwd: &Path, command: &str, env: &[(&str, &str)]) {
    let (decision, text) = fx.run_env(cwd, command, BIN, None, env);
    assert_eq!(decision, "deny", "{command:?}: {text}");
    assert!(text.contains("merge-pr.sh") && !text.contains(UNMANAGED), "{command:?}: {text}");
}

#[test]
fn a_redirect_that_splits_merge_arguments_keeps_the_ordinary_denial() {
    let fx = Fixture::new();
    for cmd in [
        "gh pr merge 12 2>&1 -R o/s",
        "gh pr merge 12 &>/dev/null --repo o/s",
        "gh pr merge 12 -R someone/other 2>&1 --repo o/s",
    ] {
        assert_redirect(&fx, &fx.other(), cmd, &[]);
    }
}

#[test]
fn a_checkout_with_remotes_on_different_hosts_keeps_the_redirect() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    for args in [
        [
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/someone/mirror.git",
        ],
        ["remote", "add", "upstream", "https://github.com/o/s.git"],
    ] {
        assert!(Command::new("git")
            .current_dir(fx.other())
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    assert_redirect(&fx, &fx.repo(), &format!("cd {other} && gh pr merge 12"), &[]);
}

#[test]
fn merge_subject_punctuation_keeps_an_explicit_repository_when_quoted() {
    let fx = Fixture::new();
    for subject in ["--subject 'Update [docs]'", "--subject=\"Update [docs]\""] {
        let cmd = format!("gh pr merge 12 -R someone/other {subject}");
        assert!(fx.unmanaged(&cmd, "someone/other"), "{cmd:?}: must name the target");
    }
    for subject in ["--subject [docs]", "--subject \"Update $DOCS\""] {
        let cmd = format!("gh pr merge 12 -R someone/other {subject}");
        assert_redirect(&fx, &fx.repo(), &cmd, &[]);
    }
}

#[test]
fn every_selector_uses_the_same_membership_decision() {
    let fx = Fixture::new();
    let session = fx.root.path().join("unregistered");
    fx.git_repo(&session, "o/unregistered", ".loom");
    let other = fx.other().display().to_string();
    let cmd = format!("cd {other} && gh pr merge 12");
    assert_redirect(&fx, &session, &format!("{cmd} -R o/unregistered"), &[]);
    assert_redirect(&fx, &session, &cmd, &[("GH_REPO", "o/unregistered")]);
    assert!(Command::new("git")
        .args([
            "-C",
            &other,
            "config",
            "remote.origin.gh-resolved",
            "o/unregistered"
        ])
        .status()
        .unwrap()
        .success());
    assert_redirect(&fx, &session, &cmd, &[]);
    // Where the merge runs is unresolved: that checkout may manage the target.
    let cmd = "cd \"$CHECKOUT\" && gh pr merge 12 -R o/unregistered";
    assert_redirect(&fx, &fx.repo(), cmd, &[]);
}

#[test]
fn a_changeable_environment_or_unseen_operand_keeps_the_redirect() {
    let fx = Fixture::new();
    let env = [("GH_REPO", "someone/elsewhere")];
    for cmd in [
        "env -u GH_REPO gh pr merge 12",
        "unset GH_REPO && gh pr merge 12",
        "env -i gh pr merge 12",
        "sudo gh pr merge 12",
    ] {
        assert_redirect(&fx, &fx.repo(), cmd, &env);
    }
    let cmd = "echo https://github.com/o/s/pull/12 | xargs -n1 gh pr merge";
    assert_redirect(&fx, &fx.other(), cmd, &[]);
}

#[test]
fn unsupported_directory_semantics_keep_the_redirect() {
    let fx = Fixture::new();
    let root = fx.root.path().display().to_string();
    let repo = fx.repo().display().to_string();
    let other = fx.other();
    std::fs::create_dir_all(fx.repo().join("src")).unwrap();
    std::os::unix::fs::symlink(fx.repo().join("src"), other.join("link")).unwrap();
    assert_redirect(&fx, &other, "cd src && gh pr merge 12", &[("CDPATH", &repo)]);
    for cmd in [
        "cd -P link/.. && gh pr merge 12".to_string(),
        "cd ./link && gh pr merge 12".to_string(),
        format!("env -C{repo} gh pr merge 12"),
        format!("env -iC {repo} gh pr merge 12"),
        format!("env -C {repo} -S 'gh pr merge 12'"),
        format!("sudo -D {repo} gh pr merge 12"),
    ] {
        assert_redirect(&fx, &other, &cmd, &[]);
    }
    // No `origin`, only an `upstream`: not a readable origin.
    let fork = fx.root.path().join("fork");
    fx.git_repo(&fork, "someone/other", "");
    assert!(Command::new("git")
        .args([
            "-C",
            &fork.display().to_string(),
            "remote",
            "rename",
            "origin",
            "upstream"
        ])
        .status()
        .unwrap()
        .success());
    assert_redirect(&fx, &fx.repo(), &format!("cd {root}/fork && gh pr merge 12"), &[]);
}

#[test]
fn a_merge_whose_target_cannot_be_worked_out_keeps_the_redirect() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    let bare = fx.root.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .arg(&bare)
        .status()
        .unwrap()
        .success());
    let bare = bare.display().to_string();
    for cmd in [
        // A `cd` or a `--repo` the shell builds.
        "cd \"$DIR\" && gh pr merge 12".to_string(),
        "cd $(repo_dir) && gh pr merge 12".to_string(),
        "gh pr merge 12 --repo \"$R\"".to_string(),
        "gh pr merge 12 --repo $OWNER/$REPO".to_string(),
        "gh pr merge 12 --repo pre-$(true)/post".to_string(),
        // What is left of the word reads as the unmanaged repository, but
        // the shell builds part of it.
        "gh pr merge 12 --repo $(true)someone/other".to_string(),
        format!("cd {other} && gh pr merge 12 --repo \"$R\""),
        // `GH_REPO` retargets a merge with no `--repo`, to an unmanaged
        // repository or away from one.
        "GH_REPO=x/y gh pr merge 12".to_string(),
        format!("cd {other} && GH_REPO=o/s gh pr merge 12"),
        // A directory with no readable origin.
        format!("cd {bare} && gh pr merge 12"),
        // Text with no position: a `$( )` body, a heredoc, a line assembled
        // and piped into a shell, even after a literal `cd`.
        "echo $(gh pr merge 12)".to_string(),
        format!("cd {other} && echo 'gh pr merge 12' | bash"),
        format!("cd {other} && bash <<'EOF'\ngh pr merge 12\nEOF"),
        "X='gh pr merge 12'; $X".to_string(),
        // Run elsewhere by its wrapper.
        format!("cd {other} && env -C /elsewhere gh pr merge 12"),
        // A `cd` the shell may have skipped, or that ran in a subshell.
        format!("make && cd {other}; gh pr merge 12"),
        format!("if true; then cd {other}; fi; gh pr merge 12"),
        format!("cd {other} || cd {other}/x; gh pr merge 12"),
        format!("cd {other} & gh pr merge 12"),
        format!("function f() {{ cd {other}; }}; gh pr merge 12"),
    ] {
        assert!(fx.redirected(&cmd), "{cmd:?}: an unknown target keeps today's denial");
    }
}

#[test]
fn a_command_with_a_managed_and_an_unmanaged_merge_keeps_the_redirect() {
    let fx = Fixture::new();
    let other = fx.other().display().to_string();
    for cmd in [
        "gh pr merge 12 --repo someone/other; gh pr merge 13".to_string(),
        format!("cd {other} && gh pr merge 12; cd {} && gh pr merge 13", fx.repo().display()),
        // An unknown aim beside an unmanaged one: the unknown may be managed.
        "gh pr merge 12 --repo someone/other; gh pr merge 13 --repo \"$R\"".to_string(),
    ] {
        assert!(fx.redirected(&cmd), "{cmd:?}: merge-pr.sh is still the remedy for one of them");
    }
    // Two unmanaged merges name both.
    assert!(fx.unmanaged("gh pr merge 12 --repo someone/other; gh pr merge 13 -R a/b", "a/b"));
}

#[test]
fn an_unmanaged_denial_logs_its_own_tag() {
    let fx = Fixture::new();
    let cmd = format!("cd {} && gh pr merge 12", fx.other().display());
    assert_eq!(fx.decision_tag(&cmd, BIN), UNMANAGED_TAG);
    // The usual redirect keeps its tag.
    assert_eq!(fx.decision_tag("gh pr merge 12", BIN), TAG);
}

#[test]
fn a_daemon_without_the_target_verb_keeps_the_redirect() {
    // The second question is optional: a daemon that answers `gh-pr-merge`
    // but predates `gh-pr-merge-target` leaves today's denial, for an
    // unmanaged target too.
    let fx = Fixture::new();
    let stub = fx.root.path().join("old-daemon");
    std::fs::write(
        &stub,
        "#!/bin/sh\n[ \"$2\" = gh-pr-merge ] || exit 2\ncase \"$4\" in *'gh pr merge'*) exit 0;; *) exit 1;; esac\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let other = fx.other().display().to_string();
    for cmd in [
        "gh pr merge 12".to_string(),
        format!("cd {other} && gh pr merge 12"),
        "gh pr merge 12 --repo someone/other".to_string(),
    ] {
        let (decision, text) = fx.run(&cmd, &stub.display().to_string());
        assert_eq!(decision, "deny", "{cmd:?}: {text}");
        assert!(text.contains("merge-pr.sh") && !text.contains("unmanaged"), "{cmd:?}: {text}");
    }
    assert!(!fx.merge_denied("ls -la", &stub.display().to_string()));
}
