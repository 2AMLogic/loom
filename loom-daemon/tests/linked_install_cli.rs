//! Linked install mode (#16399) through the real binary: `loom-daemon
//! linked-install install`, `loom-daemon init --link`, and the shell tools
//! that then run in the linked consumer.
//!
//! A subprocess suite, not an in-process unit test, because the handlers call
//! `std::process::exit` (`tests/tokens_unblock_cli.rs` is the established
//! pattern). The unit tests in `src/init/linked/tests.rs` cover the logic
//! against a stand-in daemon; this one proves the wiring: the release the
//! binary reports is the release the host tree records, the consumer it links
//! satisfies the layout's spot-check invariant with nothing but the payload
//! embedded in the binary, and a linked consumer survives verify, resync, a
//! re-link onto another channel and uninstall with the host tree untouched.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const LINKS: &[(&str, &str)] = &[
    (".loom/scripts", "scripts"),
    (".loom/roles", "roles"),
    (".loom/docs", "docs"),
    (".loom/runtimes", "runtimes"),
    (".loom/bin", "bin"),
    (".loom/hooks", "hooks"),
    (".claude/commands/loom", "commands/loom"),
    (".agents/skills/loom", "skills"),
];

struct Scratch {
    tmp: TempDir,
    root: PathBuf,
    consumer: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("link-root");
        // What an administrator creates once; no Loom command uses sudo.
        fs::create_dir_all(root.join("loom").join("versions")).unwrap();
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        let consumer = tmp.path().join("consumer");
        fs::create_dir_all(&consumer).unwrap();
        git(&consumer, &["init", "-q"]);
        fs::write(consumer.join("README.md"), "consumer\n").unwrap();
        git(&consumer, &["add", "-A"]);
        git(&consumer, &["commit", "-q", "-m", "initial"]);
        Self {
            tmp,
            root,
            consumer,
        }
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn channel(&self, name: &str) -> PathBuf {
        self.root.join("loom").join(name)
    }

    /// `loom-daemon <args>`, with this scratch directory as its home.
    fn daemon(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        command
            .args(args)
            .current_dir(self.tmp.path())
            .env("HOME", self.home())
            .env_remove("LOOM_DAEMON_LOG");
        command.output().unwrap()
    }

    fn text(output: &Output) -> String {
        format!(
            "exit {}\n--- stdout\n{}--- stderr\n{}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// A shell tool of the consumer's own (reached through its links), run
    /// in the consumer.
    fn tool(&self, script: &str, args: &[&str]) -> Output {
        Command::new("bash")
            .arg(self.consumer.join(script))
            .args(args)
            .current_dir(&self.consumer)
            .env("HOME", self.home())
            .env("LOOM_DAEMON_BIN_DIR", self.tmp.path().join("no-such-bin"))
            .env_remove("LOOM_DAEMON_LOG")
            .env_remove("LOOM_FORCE_SCOPE")
            .env_remove("LOOM_GUARD_DECISION_LOG")
            .env_remove("LOOM_SWEEP_ID")
            .env_remove("LOOM_WORKTREE_PATH")
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_ROLE")
            .output()
            .unwrap()
    }

    /// What the consumer committed, by index mode.
    fn index(&self) -> BTreeMap<String, String> {
        git(&self.consumer, &["add", "-A"]);
        git(&self.consumer, &["ls-files", "-s"])
            .lines()
            .map(|line| {
                let mut fields = line.split_whitespace();
                let mode = fields.next().unwrap().to_string();
                let path = line.split('\t').nth(1).unwrap().to_string();
                (path, mode)
            })
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = make_writable(self.tmp.path());
    }
}

fn make_writable(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            make_writable(&entry?.path())?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    } else if meta.is_file() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
    } else {
        Ok(())
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Loom Test")
        .env("GIT_AUTHOR_EMAIL", "loom@example.com")
        .env("GIT_COMMITTER_NAME", "Loom Test")
        .env("GIT_COMMITTER_EMAIL", "loom@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every entry under the link root with its size, kind and permissions: the
/// host tree before and after the consumer-side steps.
fn fingerprint(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if meta.file_type().is_symlink() {
                out.insert(rel, format!("link {}", fs::read_link(&path).unwrap().display()));
            } else if meta.is_dir() {
                out.insert(rel, "dir".into());
                walk(root, &path, out);
            } else {
                out.insert(
                    rel,
                    format!("file {} {:o}", meta.len(), meta.permissions().mode() & 0o777),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn target(scratch: &Scratch, link: &str) -> String {
    fs::read_link(scratch.consumer.join(link))
        .unwrap_or_else(|e| panic!("readlink {link}: {e}"))
        .to_string_lossy()
        .into_owned()
}

fn assert_linked_to(scratch: &Scratch, channel: &str) {
    for (link, tree) in LINKS {
        assert_eq!(
            target(scratch, link),
            scratch.channel(channel).join(tree).display().to_string(),
            "{link} is a symlink into the {channel} channel"
        );
    }
}

/// Install first, activate later: `--channel` on an installed version still
/// moves the channel, and `--dry-run` only says so.
#[test]
fn install_with_a_channel_on_an_installed_version_activates_it() {
    let fx = Scratch::new();
    let root = fx.root.to_str().unwrap();
    let out = fx.daemon(&["linked-install", "install", "--root", root]);
    assert!(out.status.success(), "install: {}", Scratch::text(&out));

    let dry = fx.daemon(&[
        "linked-install",
        "install",
        "--root",
        root,
        "--channel",
        "stable",
        "--dry-run",
    ]);
    let text = Scratch::text(&dry);
    assert!(dry.status.success(), "dry run: {text}");
    assert!(text.contains("Would point channel stable at versions/"), "{text}");
    assert!(!text.contains("Channel stable ->"), "{text}");
    assert!(!fx.channel("stable").exists(), "a dry run moves nothing");

    let out = fx.daemon(&[
        "linked-install",
        "install",
        "--root",
        root,
        "--channel",
        "stable",
    ]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "activate: {text}");
    assert!(text.contains("Channel stable -> versions/"), "{text}");
    assert!(fx.channel("stable").exists());
}

fn assert_installed_skill_paths(workspace: &Path, skills: &str) {
    let skills = workspace.join(skills);
    assert!(skills.join("loom-builder/SKILL.md").is_file());
    let dispatch = read(&skills.join("loom-sweep/references/sweep-execution-model.md"));
    assert!(dispatch.contains("location listed for loom-<role> in your skill catalog"));
    let watch = read(&skills.join("loom-watch/SKILL.md"));
    assert!(watch.contains("workspace `.loom/docs/watch-design-notes.md`"));
    let doc = regex::Regex::new(r"workspace `(\.loom/docs/[^`]+)`").unwrap();
    for name in fingerprint(&skills)
        .keys()
        .filter(|name| name.ends_with(".md"))
    {
        let content = read(&skills.join(name));
        for m in doc.captures_iter(&content) {
            assert!(workspace.join(&m[1]).is_file(), "{name} refers to missing {}", &m[1]);
        }
    }
}

#[test]
fn copied_skill_handoff_and_workspace_documentation() {
    let fx = Scratch::new();
    let defaults = concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults");
    let out = fx.daemon(&[
        "init",
        "--defaults",
        defaults,
        fx.consumer.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", Scratch::text(&out));
    assert_installed_skill_paths(&fx.consumer, ".agents/skills");
}

#[test]
fn copy_install_reports_an_oversized_skill_without_installing_a_partial_set() {
    let fx = Scratch::new();
    let defaults = fx.tmp.path().join("defaults");
    let roles = defaults.join("roles");
    let commands = defaults.join(".claude/commands/loom");
    fs::create_dir_all(&roles).unwrap();
    fs::create_dir_all(&commands).unwrap();
    fs::write(roles.join("builder.md"), "placeholder").unwrap();
    fs::write(roles.join("judge.md"), "placeholder").unwrap();
    fs::write(commands.join("builder.md"), "# Builder\n\nBuild issues.\n").unwrap();
    fs::write(
        commands.join("judge.md"),
        format!(
            "# Judge\n\nReview changes.\n\n{}\n",
            "x".repeat(loom_daemon::agent_skills::MAX_SKILL_BYTES)
        ),
    )
    .unwrap();

    let out = fx.daemon(&[
        "init",
        "--defaults",
        defaults.to_str().unwrap(),
        fx.consumer.to_str().unwrap(),
    ]);
    let result = Scratch::text(&out);
    assert!(!out.status.success(), "{result}");
    assert!(result.contains("loom-judge/SKILL.md exceeds size limit"), "{result}");
    assert!(!fx.consumer.join(".agents/skills").exists());
    assert!(!fx.consumer.join(".loom/install-metadata.json").exists());
}

/// The whole flow, once, in the order an operator runs it.
#[test]
fn linked_install_through_the_binary() {
    let fx = Scratch::new();
    let version = env!("CARGO_PKG_VERSION");
    let root = fx.root.to_str().unwrap();
    let consumer = fx.consumer.to_str().unwrap();

    // ── the host half ─────────────────────────────────────────────────────
    let out = fx.daemon(&[
        "linked-install",
        "install",
        "--root",
        root,
        "--channel",
        "stable",
    ]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "install: {text}");
    assert!(text.contains(&format!("Installed version {version}")), "{text}");
    assert!(text.contains("Channel stable -> versions/"), "{text}");
    let tree = fx.root.join("loom/versions").join(version);
    assert_eq!(read(&tree.join("VERSION")), format!("{version}\n"));
    assert_eq!(read(&tree.join("layout_version")), "1\n");
    assert_eq!(
        fs::read(tree.join("libexec/loom-daemon")).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_loom-daemon")).unwrap(),
        "the daemon beside its payload is the binary that installed it"
    );
    assert_eq!(
        fs::metadata(&tree).unwrap().permissions().mode() & 0o222,
        0,
        "the version tree is read-only"
    );

    let out = fx.daemon(&["linked-install", "list", "--root", root]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "list: {text}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("{version}  [stable]"));

    // The same release again is verified, never rewritten.
    let out = fx.daemon(&[
        "linked-install",
        "install",
        "--root",
        root,
        "--channel",
        "stable",
    ]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "reinstall: {text}");
    assert!(text.contains("byte-identical"), "{text}");
    assert!(text.contains("Channel stable already points at versions/"), "{text}");

    // ── the consumer half, from the payload embedded in the binary ────────
    let out = fx.daemon(&["init", "--link", "--link-root", root, consumer]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "init --link: {text}");
    assert!(text.contains("Linked Loom workspace to the host install."), "{text}");
    assert!(text.contains("Directory symlinks (8):"), "{text}");
    assert!(
        text.contains(&format!(
            ".loom/scripts -> {}/loom/stable/scripts",
            root.trim_end_matches('/')
        )),
        "the report names the real symlink target: {text}"
    );
    assert_linked_to(&fx, "stable");

    assert_installed_skill_paths(&fx.consumer, ".agents/skills/loom");
    let index = fx.index();
    let symlinks: Vec<&String> = index
        .iter()
        .filter(|(_, mode)| mode.as_str() == "120000")
        .map(|(path, _)| path)
        .collect();
    let committed: Vec<String> = symlinks.into_iter().cloned().collect();
    let mut expected: Vec<String> = LINKS.iter().map(|(link, _)| (*link).to_string()).collect();
    expected.sort();
    assert_eq!(committed, expected, "eight symlinks in git, and only those");
    assert!(index.contains_key(".loom/config.json"), "{index:?}");
    assert!(index.contains_key(".claude/settings.json"), "{index:?}");
    assert!(index.contains_key("CLAUDE.md"), "{index:?}");

    for absent in [
        ".loom/CLAUDE.md",
        ".loom/AGENTS.md",
        ".loom/pricing.json",
        ".loom/README.md",
        ".claude/README.md",
        ".agents/skills/loom-builder",
        ".loom/loom-source-path",
    ] {
        assert!(!fx.consumer.join(absent).exists(), "{absent} was copied in");
    }
    assert!(fx.consumer.join(".claude/agents/loom-builder.md").is_file());
    let marker: serde_json::Value =
        serde_json::from_str(&read(&fx.consumer.join(".loom/install-metadata.json"))).unwrap();
    assert_eq!(marker["mode"], "linked");
    assert_eq!(marker["channel"], "stable");
    assert_eq!(marker["link_root"], root);
    assert_eq!(marker["min_version"], version);
    for field in [
        "loom_version",
        "loom_commit",
        "install_date",
        "installed_files",
    ] {
        assert!(marker.get(field).is_none(), "{field} is forbidden in linked mode");
    }
    let settings = read(&fx.consumer.join(".claude/settings.json"));
    assert!(settings.contains(".loom/hooks/hook-wiring.sh"), "{settings}");

    let mut host_before = fingerprint(&fx.root);

    // ── the shell tools in the linked consumer ────────────────────────────
    let out = fx.tool(".loom/scripts/verify-install.sh", &["verify"]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "verify-install: {text}");
    let out = fx.tool(".loom/scripts/resync-installed.sh", &[]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "resync: {text}");
    assert!(text.contains("linked: nothing to refresh"), "{text}");
    git(&fx.consumer, &["add", "-A"]);
    git(&fx.consumer, &["commit", "-q", "-m", "link loom"]);
    assert_eq!(git(&fx.consumer, &["status", "--porcelain"]), "", "the resync wrote nothing");

    // ── a dry run and a plain init leave the linked consumer alone ────────
    let out = fx.daemon(&["init", "--link", "--link-root", root, "--dry-run", consumer]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "dry run: {text}");
    assert!(text.contains("Would link Loom workspace"), "{text}");
    assert_eq!(git(&fx.consumer, &["status", "--porcelain"]), "", "a dry run wrote nothing");

    let out = fx.daemon(&["init", consumer]);
    let text = Scratch::text(&out);
    assert_eq!(out.status.code(), Some(1), "a plain init refuses: {text}");
    assert!(text.contains("is a linked consumer"), "{text}");
    assert!(text.contains("--force"), "{text}");
    assert_linked_to(&fx, "stable");

    assert_eq!(
        fingerprint(&fx.root),
        host_before,
        "verify, resync, a dry run and a refused init wrote nothing under the link root"
    );

    // ── another channel, and back ─────────────────────────────────────────
    let out = fx.daemon(&[
        "linked-install",
        "activate",
        "--root",
        root,
        "--version",
        version,
        "--channel",
        "canary",
    ]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "activate: {text}");
    assert!(text.contains("Channel canary moved to versions/"), "{text}");
    let out = fx.daemon(&[
        "linked-install",
        "activate",
        "--root",
        root,
        "--version",
        "0.0.1",
        "--channel",
        "stable",
    ]);
    let text = Scratch::text(&out);
    assert_eq!(out.status.code(), Some(1), "an uninstalled version is refused: {text}");
    assert!(text.contains("version 0.0.1 is not installed"), "{text}");
    assert_eq!(
        fs::read_link(fx.channel("stable"))
            .unwrap()
            .to_string_lossy(),
        format!("versions/{version}"),
        "the refusal moved nothing"
    );

    // The pointer the test just moved is the one change the link root sees.
    host_before = fingerprint(&fx.root);
    let out = fx.daemon(&["init", "--link=canary", "--link-root", root, consumer]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "re-link onto canary: {text}");
    assert_linked_to(&fx, "canary");
    let marker: serde_json::Value =
        serde_json::from_str(&read(&fx.consumer.join(".loom/install-metadata.json"))).unwrap();
    assert_eq!(marker["channel"], "canary");

    let out = fx.daemon(&["linked-install", "prune", "--root", root]);
    let text = Scratch::text(&out);
    assert!(out.status.success(), "prune: {text}");
    assert!(text.contains(&format!("Kept version {version}")), "{text}");
    assert!(
        tree.join("libexec/loom-daemon").is_file(),
        "a version a channel names is never pruned"
    );

    let out = fx.daemon(&["linked-install", "list", "--root", "/nonexistent-link-root"]);
    let text = Scratch::text(&out);
    assert_eq!(out.status.code(), Some(1), "list on a missing root: {text}");
    assert!(text.contains("link root /nonexistent-link-root does not exist"), "{text}");

    // ── uninstall removes the links and nothing under the link root ──────
    let uninstall = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("scripts/uninstall-loom.sh");
    let out = Command::new("bash")
        .arg(&uninstall)
        .args(["--yes", "--local", consumer])
        .current_dir(&fx.consumer)
        .env("HOME", fx.home())
        .env("LOOM_DAEMON_BIN_DIR", fx.tmp.path().join("no-such-bin"))
        .output()
        .unwrap();
    let text = Scratch::text(&out);
    assert!(out.status.success(), "uninstall: {text}");
    for (link, _) in LINKS {
        assert!(fs::symlink_metadata(fx.consumer.join(link)).is_err(), "{link} was unlinked");
    }
    assert_eq!(fingerprint(&fx.root), host_before, "the host tree is as the installer left it");
}
