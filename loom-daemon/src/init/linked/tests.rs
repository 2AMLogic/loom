//! Linked install mode (#16399): the host version tree, the consumer that
//! commits symlinks into it, and the switch between the two modes — against
//! the real `defaults/` tree, with a stand-in for the daemon binary.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tempfile::TempDir;

use super::{consumer, host, FILES, LAYOUT_VERSION, LINKS, OMITTED};
use crate::init::payload::linked_roots;
use crate::init::{initialize_workspace_with_mode, InstallMode};
use crate::install_compat::INSTALL_METADATA_PATH;

const V1: &str = "9.9.9";
const V2: &str = "10.0.0";

/// A link root (created the way an administrator would) beside scratch
/// space, with the real `defaults/` as the payload.
struct Fixture {
    tmp: TempDir,
    root: PathBuf,
    link_root: String,
    defaults: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("link-root");
        fs::create_dir_all(root.join("loom").join("versions")).unwrap();
        let defaults = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("defaults");
        let link_root = root.to_str().unwrap().to_string();
        Self {
            tmp,
            root,
            link_root,
            defaults,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn channel(&self, name: &str) -> PathBuf {
        self.root.join("loom").join(name)
    }

    /// Install a version whose daemon is `daemon`, as
    /// `loom-daemon linked-install install` would.
    fn install(
        &self,
        version: &str,
        daemon: &[u8],
        channel: Option<&str>,
    ) -> anyhow::Result<host::InstallReport> {
        let bin = self.path(&format!("daemon-{version}"));
        fs::write(&bin, daemon).unwrap();
        host::install_tree(&self.root, version, &self.defaults, &bin, channel, false)
    }

    /// A consumer repository with one commit.
    fn consumer(&self, name: &str) -> PathBuf {
        let ws = self.path(name);
        fs::create_dir_all(&ws).unwrap();
        git(&ws, &["init", "-q"]);
        crate::test_git_helpers::configure(&ws);
        fs::write(ws.join("README.md"), "consumer\n").unwrap();
        commit(&ws);
        ws
    }

    fn opts<'a>(&'a self, channel: &'a str) -> consumer::Options<'a> {
        consumer::Options {
            link_root: self.link_root.as_str(),
            channel,
            dry_run: false,
        }
    }

    /// A copy install made the default way, committed.
    fn copy_consumer(&self, name: &str) -> PathBuf {
        let ws = self.consumer(name);
        initialize_workspace_with_mode(
            ws.to_str().unwrap(),
            self.defaults.to_str().unwrap(),
            false,
            InstallMode::Default,
        )
        .unwrap();
        commit(&ws);
        ws
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // The version trees are read-only on purpose; open them so the
        // scratch directory can go.
        let _ = make_writable(self.tmp.path());
    }
}

fn make_writable(root: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if meta.is_dir() {
        for entry in fs::read_dir(root)? {
            make_writable(&entry?.path())?;
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    } else if meta.is_file() {
        fs::set_permissions(root, fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> String {
    crate::test_git_helpers::run(dir, args)
}

fn commit(dir: &Path) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "install"]);
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn meta(ws: &Path) -> serde_json::Value {
    serde_json::from_str(&read(&ws.join(INSTALL_METADATA_PATH))).unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    kind: String,
    mode: u32,
    mtime: Option<SystemTime>,
    digest: Option<u64>,
}

/// Everything under `root` except directories named `.git`: what is there,
/// how it is permitted, when it was last written and what it holds.
fn snapshot(root: &Path) -> BTreeMap<String, Entry> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Entry>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let base = Entry {
                mode: meta.permissions().mode() & 0o7777,
                mtime: meta.modified().ok(),
                digest: None,
                kind: String::new(),
            };
            if meta.file_type().is_symlink() {
                out.insert(
                    rel,
                    Entry {
                        kind: format!("link {}", fs::read_link(&path).unwrap().display()),
                        ..base
                    },
                );
            } else if meta.is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                out.insert(
                    rel,
                    Entry {
                        kind: "dir".into(),
                        ..base
                    },
                );
                walk(root, &path, out);
            } else {
                let mut hasher = DefaultHasher::new();
                fs::read(&path).unwrap().hash(&mut hasher);
                out.insert(
                    rel,
                    Entry {
                        kind: "file".into(),
                        digest: Some(hasher.finish()),
                        ..base
                    },
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn assert_unchanged(before: &BTreeMap<String, Entry>, root: &Path, what: &str) {
    let after = snapshot(root);
    assert_eq!(&after, before, "{what}: entries changed under {}", root.display());
}

/// What is wrong with a linked consumer's layout on this disk: empty when
/// every link is a symlink into its channel and the layouts agree.
fn drift(ws: &Path) -> Vec<String> {
    let linked = consumer::linked_consumer(ws).expect("the workspace is a linked consumer");
    linked.drift(&linked_roots::seen_on_disk(ws))
}

fn read_link(path: &Path) -> String {
    fs::read_link(path)
        .unwrap_or_else(|e| panic!("readlink {}: {e}", path.display()))
        .to_string_lossy()
        .into_owned()
}

fn assert_linked(fx: &Fixture, ws: &Path, channel: &str, version: &str) {
    for dir in LINKS {
        assert_eq!(
            read_link(&ws.join(dir.at)),
            fx.channel(channel).join(dir.tree).display().to_string(),
            "{} is a symlink into the channel",
            dir.at
        );
    }
    let marker = meta(ws);
    assert_eq!(marker["mode"], "linked");
    assert_eq!(marker["channel"], channel);
    assert_eq!(marker["link_root"], fx.root.to_str().unwrap());
    assert_eq!(marker["layout_version"], LAYOUT_VERSION);
    assert_eq!(marker["min_version"], version);
    let links: Vec<&str> = marker["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(links, LINKS.iter().map(|dir| dir.at).collect::<Vec<_>>());
}

// ── the host side ─────────────────────────────────────────────────────────

#[test]
fn install_writes_a_read_only_tree_with_the_daemon_beside_the_payload() {
    let fx = Fixture::new();
    let report = fx.install(V1, b"daemon-bytes", Some("stable")).unwrap();
    assert!(report.installed);
    let tree = fx.root.join("loom/versions").join(V1);
    assert_eq!(report.tree, tree);

    assert_eq!(read(&tree.join("VERSION")), format!("{V1}\n"));
    assert_eq!(read(&tree.join("layout_version")), format!("{LAYOUT_VERSION}\n"));
    assert_eq!(fs::read(tree.join("libexec/loom-daemon")).unwrap(), b"daemon-bytes");
    for dir in LINKS {
        assert!(tree.join(dir.tree).is_dir(), "{} is in the tree", dir.tree);
    }
    for file in FILES {
        assert!(
            fs::read(tree.join(file.at)).unwrap() == fs::read(fx.defaults.join(file.from)).unwrap(),
            "{} is the shipped {}",
            file.at,
            file.from
        );
    }

    // Payload a host install does not ship, and no link inside the tree: a
    // consumer follows one link, the one it committed.
    assert!(!tree.join("scripts/tests").exists());
    assert!(!tree.join("hooks/tests").exists());
    assert!(!tree.join("hooks/example-context").exists());
    assert!(!tree.join("hooks/guard-readonly-dirs.sh.template").exists());
    assert!(tree.join("scripts/worktree.sh").is_file());
    assert!(tree.join("hooks/hook-wiring.sh").is_file());
    assert!(tree.join("roles/builder.md").is_file());
    assert!(tree.join("agents/loom-builder.md").is_file());
    assert!(tree.join("skills/loom-builder/SKILL.md").is_file());
    assert!(tree.join("commands/loom/builder.md").is_file());
    for (rel, entry) in snapshot(&tree) {
        assert!(!entry.kind.starts_with("link"), "{rel} is a symlink inside the version tree");
        assert_eq!(entry.mode & 0o222, 0, "{rel} can still be written");
    }
    assert_eq!(
        fs::metadata(&tree).unwrap().permissions().mode() & 0o222,
        0,
        "the version tree itself is read-only"
    );
}

#[test]
fn installing_a_version_does_not_activate_it_and_activation_is_one_pointer() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", None).unwrap();
    assert!(!fx.channel("stable").exists(), "--channel defaults to none");

    let report = host::activate(&fx.root, V1, "stable", false).unwrap();
    assert_eq!(report.activation, host::Activation::Moved);
    assert_eq!(report.from, None);
    assert_eq!(read_link(&fx.channel("stable")), format!("versions/{V1}"));
}

#[test]
fn reinstalling_the_same_release_reports_it_unchanged_and_writes_nothing() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let before = snapshot(&fx.root);

    let again = fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    assert!(!again.installed);
    assert_eq!(again.activated, None);
    assert_unchanged(&before, &fx.root, "a verified reinstall");
}

#[test]
fn installing_an_installed_version_with_a_channel_activates_it() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", None).unwrap();
    assert!(!fx.channel("stable").exists());

    let again = fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    assert!(!again.installed && again.already_installed);
    assert_eq!(again.activated.as_deref(), Some("stable"));
    assert_eq!(again.activation, Some(host::Activation::Moved));
    assert_eq!(read_link(&fx.channel("stable")), format!("versions/{V1}"));

    let third = fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    assert_eq!(third.activated, None);
    assert_eq!(third.activation, Some(host::Activation::Unchanged));
}

#[test]
fn a_dry_run_on_an_installed_version_plans_the_channel_and_moves_nothing() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", None).unwrap();
    let bin = fx.path("daemon-dry");
    fs::write(&bin, b"daemon-a").unwrap();
    let before = snapshot(&fx.root);

    let report =
        host::install_tree(&fx.root, V1, &fx.defaults, &bin, Some("stable"), true).unwrap();
    assert!(report.dry_run && report.already_installed);
    assert_eq!(report.activated, None);
    assert_eq!(report.activation, Some(host::Activation::Planned));
    assert_unchanged(&before, &fx.root, "a dry run");
}

#[test]
fn a_different_build_of_an_installed_version_is_refused_and_left_alone() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let before = snapshot(&fx.root);

    let refused = fx.install(V1, b"daemon-b", Some("stable"));
    let why = refused.err().unwrap().to_string();
    assert!(why.contains("already installed and differs"), "{why}");
    assert!(why.contains("libexec/loom-daemon"), "{why}");
    assert_unchanged(&before, &fx.root, "a refused reinstall");
    assert_eq!(
        fs::read_dir(fx.root.join("loom/versions")).unwrap().count(),
        1,
        "the refused build leaves no staging directory behind"
    );
}

#[test]
fn a_dry_run_builds_its_plan_away_from_the_link_root() {
    let fx = Fixture::new();
    let bin = fx.path("daemon");
    fs::write(&bin, b"daemon").unwrap();
    let before = snapshot(&fx.root);

    let report =
        host::install_tree(&fx.root, V1, &fx.defaults, &bin, Some("stable"), true).unwrap();
    assert!(report.dry_run);
    assert!(!report.installed);
    assert_eq!(report.activated, None, "a dry run moves nothing");
    assert_eq!(report.activation, Some(host::Activation::Planned));
    assert!(report.files > 100, "the plan counted the payload: {}", report.files);
    assert_unchanged(&before, &fx.root, "a dry run");
}

#[test]
fn a_missing_link_root_names_the_admin_command_and_writes_nothing() {
    let fx = Fixture::new();
    let missing = fx.path("not-created");
    let bin = fx.path("daemon");
    fs::write(&bin, b"daemon").unwrap();

    let why = host::install_tree(&missing, V1, &fx.defaults, &bin, None, false)
        .err()
        .unwrap()
        .to_string();
    assert!(why.contains("one-time machine administration step"), "{why}");
    assert!(why.contains("sudo mkdir -p -m 0755"), "{why}");
    assert!(why.contains(&missing.display().to_string()), "{why}");
    assert!(!missing.exists());
}

#[test]
fn activating_an_uninstalled_version_changes_nothing() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();

    let why = host::activate(&fx.root, V2, "stable", false)
        .err()
        .unwrap()
        .to_string();
    assert!(why.contains(&format!("version {V2} is not installed")), "{why}");
    assert!(why.contains("installed versions: 9.9.9"), "{why}");
    assert_eq!(read_link(&fx.channel("stable")), format!("versions/{V1}"));
}

#[test]
fn activation_never_replaces_a_real_path_and_rollback_is_the_same_command() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", None).unwrap();
    fx.install(V2, b"daemon-b", None).unwrap();

    let why = host::activate(&fx.root, V1, "nightly", false)
        .err()
        .unwrap()
        .to_string();
    assert!(why.contains("unknown channel"), "only stable and canary exist: {why}");

    fs::create_dir_all(fx.channel("stable")).unwrap();
    let why = host::activate(&fx.root, V1, "stable", false)
        .err()
        .unwrap()
        .to_string();
    assert!(why.contains("is a real path, not a channel symlink"), "{why}");
    assert!(fx.channel("stable").is_dir(), "a real directory is never moved");

    let moved = host::activate(&fx.root, V2, "canary", true).unwrap();
    assert_eq!(moved.activation, host::Activation::Planned);
    assert!(!fx.channel("canary").exists(), "a dry run moves nothing");

    let moved = host::activate(&fx.root, V2, "canary", false).unwrap();
    assert_eq!(moved.activation, host::Activation::Moved);
    let back = host::activate(&fx.root, V1, "canary", false).unwrap();
    assert_eq!(back.activation, host::Activation::Moved);
    assert_eq!(back.from.as_deref(), Some(format!("versions/{V2}").as_str()));
    assert_eq!(read_link(&fx.channel("canary")), format!("versions/{V1}"));
    let same = host::activate(&fx.root, V1, "canary", false).unwrap();
    assert_eq!(same.activation, host::Activation::Unchanged);
}

#[test]
fn list_names_each_version_with_its_channels_and_prune_keeps_what_they_name() {
    let fx = Fixture::new();
    assert!(host::list(&fx.root).unwrap().is_empty());

    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    fx.install(V2, b"daemon-b", Some("canary")).unwrap();
    fx.install("9.9.10", b"daemon-c", None).unwrap();
    let listed = host::list(&fx.root).unwrap();
    let summary: Vec<String> = listed
        .iter()
        .map(|v| format!("{}:{}", v.version, v.channels.join("+")))
        .collect();
    assert_eq!(summary, ["9.9.9:stable", "9.9.10:", "10.0.0:canary"]);

    let plan = host::prune(&fx.root, true).unwrap();
    assert_eq!(plan.removed, ["9.9.10"]);
    assert!(fx.root.join("loom/versions/9.9.10").is_dir(), "a dry run removes nothing");

    let pruned = host::prune(&fx.root, false).unwrap();
    assert_eq!(pruned.removed, ["9.9.10"]);
    assert_eq!(pruned.kept, [V1, V2]);
    assert!(!fx.root.join("loom/versions/9.9.10").exists());
    assert_eq!(read_link(&fx.channel("stable")), format!("versions/{V1}"));
}

#[test]
fn prune_keeps_a_version_any_symlink_under_the_link_root_names() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", None).unwrap();
    symlink(format!("versions/{V1}"), fx.root.join("loom").join("rollback")).unwrap();

    let pruned = host::prune(&fx.root, false).unwrap();
    assert_eq!(pruned.kept, [V1]);
    assert!(pruned.removed.is_empty());
}

// ── the consumer side ──────────────────────────────────────────────────────

#[test]
fn a_linked_consumer_commits_exactly_the_layouts_symlinks_and_no_payload_copies() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("fresh");
    let host_before = snapshot(&fx.root);

    let report =
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
            .unwrap();
    assert_linked(&fx, &ws, "stable", V1);
    assert_eq!(report.linked.len(), 8);
    assert!(report.replaced.is_empty(), "nothing was copied there before");
    assert!(
        report.removed.is_empty(),
        "nothing the consumer held was removed on a fresh link: {:?}",
        report.removed
    );

    // The spot-check invariant (L3): eight symlinks in git, and no per-file link.
    git(&ws, &["add", "-A"]);
    let mut links: Vec<String> = git(&ws, &["ls-files", "-s"])
        .lines()
        .filter(|line| line.starts_with("120000 "))
        .map(|line| line.split('\t').nth(1).unwrap().to_string())
        .collect();
    links.sort();
    let mut layout: Vec<String> = LINKS.iter().map(|dir| dir.at.to_string()).collect();
    layout.sort();
    assert_eq!(links, layout, "the eight links, and only those, are committed as symlinks");
    let per_file_links = snapshot(&ws)
        .into_iter()
        .filter(|(rel, entry)| entry.kind.starts_with("link") && !links.contains(rel))
        .count();
    assert_eq!(per_file_links, 0, "no per-file symlink was committed");

    // Payload a copy install writes as files is the channel's now.
    for file in OMITTED {
        assert!(!ws.join(file.at).exists(), "{} was copied in", file.at);
    }
    assert!(!ws.join(".loom/loom-source-path").exists(), "no source sidecar in linked mode");
    assert!(
        !ws.join(".agents/skills").join("loom-builder").exists(),
        "the skills link delivers the materialized copies"
    );

    // The consumer-owned half of an install is all there.
    assert!(serde_json::from_str::<serde_json::Value>(&read(&ws.join(".loom/config.json"))).is_ok());
    assert!(ws.join(".loom/config/skill-routes.json").is_file());
    let settings = read(&ws.join(".claude/settings.json"));
    assert!(settings.contains(".loom/hooks/hook-wiring.sh"), "{settings}");
    assert!(settings.contains(".loom/hooks/guard-destructive.sh"), "{settings}");
    assert!(report.wired_hooks);
    assert!(read(&ws.join("CLAUDE.md")).contains("<!-- BEGIN LOOM ORCHESTRATION -->"));
    assert!(read(&ws.join("AGENTS.md")).contains("<!-- BEGIN LOOM ORCHESTRATION (AGENTS) -->"));
    assert!(read(&ws.join(".gitignore")).contains("# >>> loom-managed (do not edit) >>>"));
    assert!(read(&ws.join(".github/labels.yml")).contains("# BEGIN LOOM LABELS"));
    assert_eq!(
        fs::read(ws.join(".claude/agents/loom-builder.md")).unwrap(),
        fs::read(fx.channel("stable").join("agents/loom-builder.md")).unwrap(),
        "the subagent stubs are copied from the channel"
    );

    let marker = meta(&ws);
    for field in [
        "loom_version",
        "loom_commit",
        "install_date",
        "last_resync",
        "requires_daemon",
        "installed_files",
    ] {
        assert!(marker.get(field).is_none(), "{field} is forbidden in linked mode");
    }
    let installed = marker["installed_links"].as_array().unwrap();
    assert_eq!(installed.len(), 8);
    assert_eq!(installed[0]["path"], ".loom/scripts");
    assert_eq!(
        installed[0]["target"],
        fx.channel("stable").join("scripts").display().to_string()
    );

    assert_unchanged(&host_before, &fx.root, "linking a consumer");
}

#[test]
fn linking_writes_nothing_under_a_writable_link_root_either() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    make_writable(&fx.root.join("loom/versions")).unwrap();
    let before = snapshot(&fx.root);
    let ws = fx.consumer("fresh");

    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    // The consumer-owned pass runs scripts out of the tree through the links.
    git(&ws, &["add", "-A"]);
    assert_unchanged(&before, &fx.root, "linking against a writable host tree");
}

#[test]
fn the_marker_is_what_makes_a_workspace_a_linked_consumer() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("fresh");
    assert!(consumer::linked_consumer(&ws).is_none());

    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    let linked = consumer::linked_consumer(&ws).unwrap();
    assert_eq!(linked.channel, "stable");
    assert_eq!(linked.link_root, fx.root.to_str().unwrap());
    assert_eq!(linked.layout_version, Some(LAYOUT_VERSION));
}

#[test]
fn copy_to_linked_removes_the_payload_copies_and_keeps_what_the_consumer_owns() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("copy");
    // The consumer's own edits to two files Loom also ships.
    let config = ws.join(".loom/config.json");
    let mut value: serde_json::Value = serde_json::from_str(&read(&config)).unwrap();
    value["consumer"] = serde_json::json!(true);
    fs::write(&config, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    fs::write(ws.join(".loom/CLAUDE.md"), "# consumer notes\n").unwrap();
    commit(&ws);
    // An untracked note and a local edit at a shipped path both quote the
    // marker. The linked install must leave their contents and mtime alone.
    let quoted_text =
        format!("# Note\n\nThe installer keys on\n\n```\n{}\n```\n", crate::agent_skills::MARKER);
    let quoted = ".agents/skills/loom-builder/references/note.md";
    let skill = ".agents/skills/loom-builder/SKILL.md";
    let edited = ".agents/skills/loom-judge/SKILL.md";
    assert!(ws.join(edited).is_file(), "fixture ships {edited}");
    let times = fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH);
    for path in [quoted, edited] {
        fs::write(ws.join(path), &quoted_text).unwrap();
        fs::File::open(ws.join(path))
            .unwrap()
            .set_times(times)
            .unwrap();
    }
    // Unreadable notes do not hold up migration. They cannot be proven generated.
    let unreadable = ws.join(".agents/skills/loom-builder/references/unreadable.md");
    fs::write(&unreadable, &quoted_text).unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    let host_before = snapshot(&fx.root);

    let report =
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"));
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
    let report = report.unwrap();
    assert_linked(&fx, &ws, "stable", V1);
    assert_eq!(
        report.replaced,
        [
            ".loom/scripts",
            ".loom/roles",
            ".loom/docs",
            ".loom/runtimes",
            ".loom/bin",
            ".loom/hooks",
            ".claude/commands/loom",
        ],
        "every payload directory that held a copy"
    );

    for path in [quoted, edited] {
        let file = ws.join(path);
        assert_eq!(read(&file), quoted_text, "{path} contents changed");
        assert_eq!(
            file.metadata().unwrap().modified().unwrap(),
            SystemTime::UNIX_EPOCH,
            "{path} was rewritten"
        );
        for list in [&report.removed, &report.init.updated, &report.init.removed] {
            assert!(!list.iter().any(|p| p == path), "{path} is reported changed: {list:?}");
        }
    }
    assert_eq!(read(&unreadable), quoted_text);

    // Loom's unmodified copies go.
    for path in [
        ".loom/README.md",
        ".loom/pricing.json",
        ".loom/AGENTS.md",
        ".loom/credentials.md.example",
        ".claude/README.md",
        ".github/CONFIGURATION.md",
    ] {
        assert!(!ws.join(path).exists(), "{path} is still a copy");
        assert!(report.removed.iter().any(|p| p == path), "{path} is reported removed");
    }
    assert!(
        report.removed.iter().any(|p| p == skill),
        "the materialized skills are reported removed: {:?}",
        report.removed
    );
    assert!(!ws.join(skill).exists(), "the materialized skill copy is gone");

    // What the consumer changed stays exactly as it was.
    assert_eq!(read(&ws.join(".loom/CLAUDE.md")), "# consumer notes\n");
    assert_eq!(report.kept, [".loom/CLAUDE.md"]);
    let kept: serde_json::Value = serde_json::from_str(&read(&config)).unwrap();
    assert_eq!(kept["consumer"], true);
    assert_unchanged(&host_before, &fx.root, "copy to linked");
}

#[test]
fn a_pin_refuses_the_link_before_anything_is_written() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("pinned");
    fs::write(ws.join(".loom/resync-ignore"), "# ours\nhooks/post-worktree.sh\n\n").unwrap();
    let before = snapshot(&ws);

    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
        .err()
        .unwrap();
    assert!(why.contains(".loom/resync-ignore pins 1 path(s)"), "{why}");
    assert!(why.contains(".loom/resync-ignore: hooks/post-worktree.sh"), "{why}");
    assert!(why.contains("Nothing was changed"), "{why}");
    assert!(why.contains(".loom-project/hooks/"), "{why}");
    assert!(why.contains("Stay on copy mode"), "{why}");
    assert_unchanged(&before, &ws, "a refused link");
}

#[test]
fn a_repo_owned_file_inside_a_payload_directory_is_named_and_refuses_the_link() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    for (rel, dir) in [
        (".loom/roles/designer.md", ".loom/roles"),
        (".loom/hooks/post-worktree.sh", ".loom/hooks"),
        (".loom/scripts/local.sh", ".loom/scripts"),
    ] {
        let ws = fx.copy_consumer(&format!("owned-{}", dir.replace('/', "-")));
        fs::write(ws.join(rel), "repo-owned\n").unwrap();
        commit(&ws);
        let before = snapshot(&ws);

        let why =
            consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
                .err()
                .unwrap();
        assert!(why.contains(rel), "the offending path is named: {why}");
        assert!(why.contains("Nothing was changed"), "{why}");
        assert_unchanged(&before, &ws, rel);
    }
}

#[test]
fn uncommitted_changes_under_a_payload_directory_refuse_the_link() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("dirty");
    fs::write(ws.join(".loom/roles/builder.md"), "edited but not committed\n").unwrap();
    let before = snapshot(&ws);

    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
        .err()
        .unwrap();
    assert!(why.contains("uncommitted changes"), "{why}");
    assert!(why.contains(".loom/roles/builder.md"), "{why}");
    assert_unchanged(&before, &ws, "a refused link over uncommitted work");
}

#[test]
fn a_host_that_cannot_be_linked_into_is_refused_by_name() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("plain");

    // No channel on this host.
    let empty = Fixture::new();
    let why =
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &empty.opts("stable"))
            .err()
            .unwrap();
    assert!(why.contains("host channel"), "{why}");
    assert!(why.contains("linked-install install"), "{why}");

    // An unknown channel, and a relative link root.
    let why =
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("nightly"))
            .err()
            .unwrap();
    assert!(why.contains("unknown channel"), "{why}");
    let relative = consumer::Options {
        link_root: "relative/root",
        channel: "stable",
        dry_run: false,
    };
    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &relative)
        .err()
        .unwrap();
    assert!(why.contains("must be an absolute path"), "{why}");

    // A channel of another layout.
    fake_channel(&fx.root, "canary", "2");
    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("canary"))
        .err()
        .unwrap();
    assert!(why.contains("serves layout_version 2"), "{why}");
    assert!(why.contains("Upgrade loom-daemon"), "{why}");
}

#[test]
fn a_symlink_loom_did_not_make_is_never_repointed() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("own-link");
    fs::create_dir_all(ws.join(".loom")).unwrap();
    fs::create_dir_all(ws.join("shared/scripts")).unwrap();
    fs::write(ws.join("shared/scripts/x.sh"), "# the consumer's own\n").unwrap();
    symlink(ws.join("shared/scripts"), ws.join(".loom/scripts")).unwrap();
    let before = snapshot(&ws);

    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
        .err()
        .unwrap();
    assert!(why.contains("never re-points a link it did not make"), "{why}");
    assert!(why.contains(".loom/scripts -> "), "{why}");
    assert_unchanged(&before, &ws, "a link the consumer made itself");
}

#[test]
fn the_cli_parses_both_halves() {
    use crate::cli::linked_install::LinkedCommand;
    use crate::cli::script_ports::ScriptPortCommand;
    use crate::cli::whole_cli_parse::try_parse_cli;
    use crate::cli::Commands;

    fn command(args: &[&str]) -> Commands {
        try_parse_cli(args)
            .unwrap_or_else(|e| panic!("{}: {e}", args.join(" ")))
            .command
            .expect("a command")
    }

    fn init(args: &[&str]) -> (Option<String>, String, String) {
        match command(args) {
            Commands::Init(args) => (args.link, args.link_root, args.workspace),
            _ => panic!("not an init: {}", args.join(" ")),
        }
    }

    // `--link` alone is the stable channel; a value, when given, is attached.
    assert_eq!(
        init(&["loom-daemon", "init", "--link", "/repo"]),
        (Some("stable".to_string()), "/opt/2amlogic".to_string(), "/repo".to_string())
    );
    assert_eq!(
        init(&[
            "loom-daemon",
            "init",
            "--link=canary",
            "--link-root",
            "/lr",
            "/repo"
        ]),
        (Some("canary".to_string()), "/lr".to_string(), "/repo".to_string())
    );
    // A detached word after `--link` is the workspace, never the channel.
    assert_eq!(init(&["loom-daemon", "init", "--link", "canary"]).2, "canary");
    assert_eq!(init(&["loom-daemon", "init", "/repo"]).0, None, "copy mode stays the default");

    fn linked(args: &[&str]) -> LinkedCommand {
        match command(args) {
            Commands::ScriptPorts(ScriptPortCommand::LinkedInstall(cmd)) => cmd,
            _ => panic!("not linked-install: {}", args.join(" ")),
        }
    }
    assert!(matches!(
        linked(&["loom-daemon", "linked-install", "list", "--root", "/lr"]),
        LinkedCommand::List { root } if root == "/lr"
    ));
    assert!(matches!(
        linked(&[
            "loom-daemon",
            "linked-install",
            "activate",
            "--version",
            "1.2.3",
            "--channel",
            "canary"
        ]),
        LinkedCommand::Activate { version, channel, .. } if version == "1.2.3" && channel == "canary"
    ));
    assert!(matches!(
        linked(&["loom-daemon", "linked-install", "install"]),
        LinkedCommand::Install { root, channel: None, dry_run: false } if root == "/opt/2amlogic"
    ));
    assert!(
        try_parse_cli(&[
            "loom-daemon",
            "linked-install",
            "activate",
            "--version",
            "1"
        ])
        .is_err(),
        "activate needs a channel"
    );
}

#[test]
fn the_loom_source_repository_is_never_linked() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("source");
    fs::write(ws.join(".loom-source"), "").unwrap();

    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
        .err()
        .unwrap();
    assert!(why.contains("source repository is never linked"), "{why}");
}

#[test]
fn a_dry_run_reports_the_whole_plan_and_writes_nothing() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("plan");
    let before = snapshot(&ws);
    let mut opts = fx.opts("stable");
    opts.dry_run = true;

    let report = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &opts).unwrap();
    assert!(report.dry_run);
    assert_eq!(report.linked.len(), 8);
    assert_eq!(report.replaced.len(), 7);
    assert!(report.removed.iter().any(|p| p == ".loom/README.md"));
    assert_unchanged(&before, &ws, "a dry run over a copy consumer");
    assert!(consumer::linked_consumer(&ws).is_none(), "no marker was written");

    // A dry run meets the same refusals.
    fs::write(ws.join(".loom/resync-ignore"), "hooks/post-worktree.sh\n").unwrap();
    assert!(
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &opts).is_err(),
        "the pin refuses a dry run too"
    );
}

#[test]
fn relinking_is_idempotent_and_repoints_another_channel() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    fx.install(V2, b"daemon-b", Some("canary")).unwrap();
    let ws = fx.consumer("relink");

    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    let before = snapshot(&ws);
    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    // What linking owns is as it was: the links, the marker and the stubs.
    // (The guides and settings.json are re-merged by the consumer-owned pass
    // exactly as a copy-mode reinstall re-merges them.)
    let owned = |rel: &str| {
        LINKS.iter().any(|dir| dir.at == rel)
            || rel == INSTALL_METADATA_PATH
            || rel.starts_with(".claude/agents/loom-")
    };
    let after = snapshot(&ws);
    // Rewritten with the same bytes is unchanged: the marker and the stubs
    // are written again on every link.
    let differs: Vec<&str> = after
        .iter()
        .filter(|(rel, entry)| {
            owned(rel)
                && !matches!(
                    before.get(*rel),
                    Some(prior) if prior.kind == entry.kind
                        && prior.mode == entry.mode
                        && prior.digest == entry.digest
                )
        })
        .map(|(rel, _)| rel.as_str())
        .collect();
    assert!(
        differs.is_empty(),
        "a second link over the same channel changes no link, marker or stub: {differs:?}"
    );
    assert!(
        OMITTED.iter().all(|file| !ws.join(file.at).exists()),
        "no copy-mode payload came back with the second link"
    );

    let report =
        consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("canary"))
            .unwrap();
    assert!(report.replaced.is_empty(), "links are re-pointed, not replaced through a copy");
    assert_linked(&fx, &ws, "canary", V2);
}

#[test]
fn activating_a_newer_version_leaves_the_linked_consumer_exactly_as_it_is() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("rolled");
    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    commit(&ws);
    let before = snapshot(&ws);
    let head = git(&ws, &["rev-parse", "HEAD"]);

    fx.install(V2, b"daemon-b", None).unwrap();
    host::activate(&fx.root, V2, "stable", false).unwrap();
    assert_eq!(read_link(&fx.channel("stable")), format!("versions/{V2}"));

    assert_unchanged(&before, &ws, "a channel move");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "", "no diff after the activation");
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), head, "no commit after the activation");
    assert_eq!(
        ws.join(".loom/scripts").canonicalize().unwrap(),
        fx.root
            .join("loom/versions")
            .join(V2)
            .join("scripts")
            .canonicalize()
            .unwrap(),
        "the consumer's link now resolves into the newer version tree"
    );
    assert!(drift(&ws).is_empty(), "{:?}", drift(&ws));
}

#[test]
fn a_plain_init_leaves_a_linked_consumer_alone_until_forced() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.copy_consumer("switch");
    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    commit(&ws);
    let before = snapshot(&ws);
    let host_before = snapshot(&fx.root);
    let init = |force| {
        initialize_workspace_with_mode(
            ws.to_str().unwrap(),
            fx.defaults.to_str().unwrap(),
            force,
            InstallMode::Default,
        )
    };

    let why = init(false).err().unwrap();
    assert!(why.contains("is a linked consumer"), "{why}");
    assert!(why.contains("--force"), "{why}");
    assert!(why.contains("Nothing was changed"), "{why}");
    assert_unchanged(&before, &ws, "a plain init over a linked consumer");

    let report = init(true).unwrap();
    for dir in LINKS {
        assert!(
            report.removed.contains(&dir.at.to_string()),
            "{:?}: {:?}",
            dir.at,
            report.removed
        );
        // Gone, or — for `.agents/skills/loom`, which a copy install never
        // had — never a symlink again.
        assert!(
            fs::symlink_metadata(ws.join(dir.at))
                .map_or(true, |meta| !meta.file_type().is_symlink()),
            "{} is still a symlink",
            dir.at
        );
    }
    assert!(report.linked.is_empty(), "nothing is linked any more: {:?}", report.linked);
    assert!(ws.join(".loom/scripts/worktree.sh").is_file());
    assert!(ws.join(".loom/roles/builder.md").is_file());
    assert!(ws.join(".loom/CLAUDE.md").is_file());
    assert!(ws.join(".claude/commands/loom/builder.md").is_file());
    assert!(consumer::linked_consumer(&ws).is_none());
    let marker = meta(&ws);
    assert!(marker["loom_version"].is_string());
    assert!(marker.get("mode").is_none());
    assert_unchanged(&host_before, &fx.root, "the switch back to a copy install");
}

#[test]
fn a_channel_moved_to_another_layout_is_refused_and_nothing_is_written() {
    let fx = Fixture::new();
    fx.install(V1, b"daemon-a", Some("stable")).unwrap();
    let ws = fx.consumer("layout");
    consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable")).unwrap();
    commit(&ws);
    let before = snapshot(&ws);
    make_writable(&fx.channel("stable").canonicalize().unwrap()).unwrap();
    fs::write(fx.channel("stable").join("layout_version"), "2\n").unwrap();

    let why = consumer::install(&ws, &fx.defaults, InstallMode::Default, false, &fx.opts("stable"))
        .err()
        .unwrap();
    assert!(why.contains("serves layout_version 2"), "{why}");
    assert_unchanged(&before, &ws, "a refused re-link");
    assert!(
        drift(&ws)
            .iter()
            .any(|p| p.contains("layout_version 1 differs from the host channel's 2")),
        "{:?}",
        drift(&ws)
    );
}

/// The shape of a host channel without the payload: `VERSION`,
/// `layout_version` and an empty directory for every link of the layout.
fn fake_channel(root: &Path, name: &str, layout: &str) {
    let channel = root.join("loom").join(name);
    fs::create_dir_all(&channel).unwrap();
    fs::write(channel.join("VERSION"), "0.0.1\n").unwrap();
    fs::write(channel.join("layout_version"), format!("{layout}\n")).unwrap();
    for dir in LINKS {
        fs::create_dir_all(channel.join(dir.tree)).unwrap();
    }
}
