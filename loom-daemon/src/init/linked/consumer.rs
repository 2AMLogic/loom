//! The consumer side of linked install mode (#16399): a workspace whose Loom
//! payload directories are symlinks into a host channel.
//!
//! `init --link`, and any later `init --link` over a linked consumer, runs the
//! consumer-owned half of an install — configuration, merged files, hook
//! wiring — and delivers the payload as the layout's directory symlinks.
//! Everything is checked before anything is written: a consumer that pins
//! paths in `.loom/resync-ignore`, or that holds a file Loom does not ship
//! inside a directory about to become a link, is refused by name and left
//! untouched.
//!
//! A plain `init` over a linked consumer is the way back to a copy install
//! (`--force`, never without it): the links go, and only the links. Nothing
//! here ever writes under `<link-root>`.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use super::super::post_init::{find_overbroad_loom_patterns, generate_manifest};
use super::super::repo_owned::{parse_resync_ignore, Ownership, OwnershipBoundary};
use super::super::scaffolding::setup_repository_scaffolding;
use super::super::{
    install_config_dir_files, is_symlink, merge_config_file, update_gitignore, InitReport,
    InstallMode,
};
use super::{channel_dir, validate_channel, Dir, File, FILES, LAYOUT_VERSION, LINKS, OMITTED};
use crate::init::hook_wiring::{wire, Wired};
use crate::init::payload::linked_roots::LinkedInstall;
use crate::init::payload::Payload;
use crate::install_compat::INSTALL_METADATA_PATH;

const RESYNC_IGNORE: &str = ".loom/resync-ignore";
const RESYNC_PIN_BASE: &str = ".loom/resync-pin-base";
const SOURCE_SIDECAR: &str = ".loom/loom-source-path";
const SETTINGS: &str = ".claude/settings.json";
const AGENTS: &str = ".claude/agents";
const SKILLS: &str = ".agents/skills";

/// Directories a payload link is created inside. None may be a symlink: a
/// link is never placed through one.
const PARENTS: &[&str] = &[
    ".loom",
    ".claude",
    ".claude/commands",
    ".agents",
    ".agents/skills",
];

#[derive(Debug, Clone, Copy)]
pub(crate) struct Options<'a> {
    pub(crate) link_root: &'a str,
    pub(crate) channel: &'a str,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) link_root: String,
    pub(crate) channel: String,
    /// The host version the channel serves.
    pub(crate) version: String,
    pub(crate) dry_run: bool,
    /// Every committed directory symlink, linked by this run or already.
    pub(crate) linked: Vec<String>,
    /// Payload directories that held a copy and were replaced by a link.
    pub(crate) replaced: Vec<String>,
    /// Copy-mode payload removed from the consumer.
    pub(crate) removed: Vec<String>,
    /// Payload files left alone because the consumer changed them.
    pub(crate) kept: Vec<String>,
    pub(crate) warnings: Vec<String>,
    /// Whether the project-level guard hooks were wired into `.claude/settings.json`.
    pub(crate) wired_hooks: bool,
    /// What the consumer-owned pass wrote.
    pub(crate) init: InitReport,
}

/// What is at a link's path before this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Absent,
    Linked,
    Copy,
    /// A regular file, or anything else a symlink cannot replace.
    Occupied,
}

struct Checked {
    /// The link root as the consumer commits it.
    link_root: String,
    /// The channel's name.
    name: String,
    /// The host directory the links point into.
    channel: PathBuf,
    version: String,
    states: Vec<State>,
    warnings: Vec<String>,
}

impl Checked {
    fn state(&self, at: &str) -> State {
        LINKS
            .iter()
            .position(|dir| dir.at == at)
            .map_or(State::Absent, |i| self.states[i])
    }
}

fn read_field(dir: &Path, name: &str) -> Result<String, String> {
    let path = dir.join(name);
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("host channel: cannot read {}: {e}", path.display()))?;
    let value = raw.trim();
    if value.is_empty() {
        return Err(format!("host channel: {} is empty", path.display()));
    }
    Ok(value.to_string())
}

/// Why a plain `init` leaves a linked consumer alone.
pub(crate) fn refuse_copy(workspace: &Path, linked: &LinkedInstall) -> String {
    format!(
        "{} is a linked consumer (link root {}, channel {}, layout {}): its Loom payload is the host install's, \
         reached through the {} symlink(s) its .loom/install-metadata.json records, so there is \
         no payload to copy. Nothing was changed. To switch it back to a copy install pass \
         --force (the symlinks are removed and the payload is copied in; the host install is \
         never touched); to re-link it pass --link.",
        workspace.display(),
        linked.link_root.trim_end_matches('/'),
        linked.channel,
        linked
            .layout_version
            .map_or_else(|| "?".to_string(), |v| v.to_string()),
        linked.links.len()
    )
}

/// Remove the symlinks a linked consumer's marker records, and the marker
/// with them: the first half of a switch back to a copy install. Only a
/// symlink is removed, never what it points at and never a real directory
/// (a partially linked consumer keeps its copies for the copy pass to sync).
/// Returns what was unlinked, workspace-relative.
///
/// # Errors
///
/// A link cannot be unlinked.
pub(crate) fn unlink(workspace: &Path, linked: &LinkedInstall) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    for rel in &linked.links {
        let inside = Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        let path = workspace.join(rel);
        if !inside || !is_symlink(&path) {
            continue;
        }
        fs::remove_file(&path).map_err(|e| format!("cannot unlink {}: {e}", path.display()))?;
        removed.push(rel.clone());
    }
    let marker = workspace.join(INSTALL_METADATA_PATH);
    if marker.is_file() {
        fs::remove_file(&marker).map_err(|e| format!("cannot remove {}: {e}", marker.display()))?;
    }
    Ok(removed)
}

fn pins_refusal(pins: &[String]) -> String {
    let mut listed = String::new();
    for pin in pins {
        listed.push_str(&format!("  {RESYNC_IGNORE}: {pin}\n"));
    }
    format!(
        "Refusing to link this repository: {RESYNC_IGNORE} pins {} path(s), and linked mode \
         replaces the managed directories with symlinks into a shared, read-only host install, \
         so a per-file pin or fork cannot be held inside them. Nothing was changed.\n\nActive \
         pins:\n{listed}\nResolve by one of:\n  1. Move repo-owned extensions (hooks/post-worktree.sh, \
         custom roles, local scripts) to .loom-project/hooks/, .loom-project/roles/, or a \
         repo-owned directory, then remove those entries from {RESYNC_IGNORE} (and \
         {RESYNC_PIN_BASE} if present).\n  2. Replace a behavioral fork of a shipped Loom file \
         with Loom's runtime configuration tiers (.loom/config.json, .loom-project/project.json, \
         .loom-local/local.json), or upstream the change to 2AMLogic/loom, then remove the pin.\n  \
         3. Stay on copy mode (the default) if this repository requires a permanent fork of a \
         shipped Loom file.",
        pins.len()
    )
}

fn files_refusal(offending: &[String]) -> String {
    let mut listed = String::new();
    for path in offending {
        listed.push_str(&format!("  {path}\n"));
    }
    format!(
        "Refusing to link this repository: {} path(s) under the payload directories are not \
         Loom's (or sit where a link itself must go), and a directory symlink cannot hold them. \
         Nothing was changed.\n\n{listed}\nMove repo-owned hooks to .loom-project/hooks/, custom \
         roles to .loom-project/roles/, and custom scripts outside .loom/scripts/ (a copy-mode \
         `loom-daemon init` moves the first two for you), or stay on copy mode.",
        offending.len()
    )
}

/// Every file under a real payload directory that Loom cannot show it ships
/// now or installed before — the files a copy install's own clean sweep would
/// preserve (`OwnershipBoundary::classify`, #16396).
fn foreign_files(
    defaults: &Path,
    ownership: &OwnershipBoundary,
    dir: &Dir,
    path: &Path,
    under: &str,
    offending: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let rel_under = Path::new(under).join(entry.file_name());
        let rel = format!("{}/{}", dir.at, rel_under.display());
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            foreign_files(
                defaults,
                ownership,
                dir,
                &entry.path(),
                &rel_under.to_string_lossy(),
                offending,
            );
        } else {
            let shipped_now = meta.is_file() && defaults.join(dir.from).join(&rel_under).is_file();
            if !matches!(ownership.classify(&rel, shipped_now), Ownership::Loom) {
                offending.push(rel);
            }
        }
    }
}

/// Tracked paths under the payload directories with uncommitted changes:
/// replacing those directories would discard them.
fn uncommitted(workspace: &Path, paths: &[&str]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--porcelain", "-uno", "--"])
        .args(paths)
        .output()
        .map_err(|e| format!("cannot run git status in {}: {e}", workspace.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git status failed in {}: {}",
            workspace.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.get(3..).map(str::to_string))
        .collect())
}

fn check(workspace: &Path, defaults: &Path, opts: &Options<'_>) -> Result<Checked, String> {
    if !opts.link_root.starts_with('/') {
        return Err(format!(
            "link root {:?} must be an absolute path: the consumer commits it in every symlink",
            opts.link_root
        ));
    }
    validate_channel(opts.channel).map_err(|e| e.to_string())?;
    let channel = PathBuf::from(channel_dir(opts.link_root, opts.channel));
    if !fs::metadata(&channel).is_ok_and(|meta| meta.is_dir()) {
        return Err(format!(
            "host channel {} is not on this host. Install the payload first: loom-daemon \
             linked-install install --root {} --channel {}",
            channel.display(),
            opts.link_root.trim_end_matches('/'),
            opts.channel
        ));
    }
    let version = read_field(&channel, "VERSION")?;
    let layout: u64 = read_field(&channel, "layout_version").and_then(|raw| {
        raw.parse().map_err(|_| {
            format!("host channel: {}/layout_version is not an integer", channel.display())
        })
    })?;
    if layout != LAYOUT_VERSION {
        let remedy = if layout > LAYOUT_VERSION {
            "Upgrade loom-daemon to link into it."
        } else {
            "Re-install that version with a current loom-daemon."
        };
        return Err(format!(
            "host channel {} serves layout_version {layout}; this loom-daemon installs layout \
             {LAYOUT_VERSION}. {remedy}",
            channel.display()
        ));
    }
    for dir in LINKS {
        if !fs::metadata(channel.join(dir.tree)).is_ok_and(|meta| meta.is_dir()) {
            return Err(format!(
                "host channel {} has no {}/ directory: it is not a complete install",
                channel.display(),
                dir.tree
            ));
        }
    }
    if crate::init::is_loom_source_repo(workspace) {
        return Err(
            "the Loom source repository is never linked into a host install: its payload is the \
             source tree"
                .to_string(),
        );
    }
    let bad = find_overbroad_loom_patterns(workspace);
    if !bad.is_empty() {
        return Err(format!(
            "Refusing to link: .gitignore contains pattern(s) that would keep the committed \
             payload symlinks out of git: {}. Remove or scope these patterns before linking.",
            bad.join(", ")
        ));
    }

    let mut pins: Vec<String> = parse_resync_ignore(&workspace.join(RESYNC_IGNORE))
        .into_iter()
        .collect();
    pins.sort();
    if !pins.is_empty() {
        return Err(pins_refusal(&pins));
    }
    let mut warnings = Vec::new();
    if workspace.join(RESYNC_PIN_BASE).is_file() {
        warnings.push(format!(
            "{RESYNC_PIN_BASE} has no active pin left in {RESYNC_IGNORE}; the sidecar can be removed"
        ));
    }

    let ownership = OwnershipBoundary::load(workspace);
    let ours = format!("{}/loom/", opts.link_root.trim_end_matches('/'));
    let mut offending = Vec::new();
    let mut foreign_links = Vec::new();
    let mut states = Vec::new();
    for dir in LINKS {
        let path = workspace.join(dir.at);
        let state = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // A link Loom made points into this link root. Anything else
                // at a payload path is the consumer's arrangement, and is
                // never re-pointed.
                if !fs::read_link(&path)
                    .is_ok_and(|target| target.to_string_lossy().starts_with(&ours))
                {
                    foreign_links.push(dir.at.to_string());
                }
                State::Linked
            }
            Ok(meta) if meta.is_dir() => {
                foreign_files(defaults, &ownership, dir, &path, "", &mut offending);
                State::Copy
            }
            Ok(_) => {
                offending.push(dir.at.to_string());
                State::Occupied
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => State::Absent,
            Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
        };
        states.push(state);
    }
    if !foreign_links.is_empty() {
        let mut listed = String::new();
        for path in &foreign_links {
            let target = fs::read_link(workspace.join(path))
                .map(|t| t.to_string_lossy().into_owned())
                .unwrap_or_default();
            listed.push_str(&format!("  {path} -> {target}\n"));
        }
        return Err(format!(
            "Refusing to link: {} symlink(s) already sit where the payload links go, and none \
             points into {}. Linked mode never re-points a link it did not make. Nothing was \
             changed.\n\n{listed}\nRemove them yourself, or stay on copy mode.",
            foreign_links.len(),
            opts.link_root.trim_end_matches('/')
        ));
    }
    if !offending.is_empty() {
        offending.sort();
        offending.dedup();
        return Err(files_refusal(&offending));
    }

    let dirty = uncommitted(workspace, &LINKS.iter().map(|dir| dir.at).collect::<Vec<_>>())?;
    if !dirty.is_empty() {
        let mut listed = String::new();
        for path in &dirty {
            listed.push_str(&format!("  {path}\n"));
        }
        return Err(format!(
            "Refusing to link: {} tracked path(s) under the payload directories have uncommitted \
             changes that replacing those directories with symlinks would discard. Commit or \
             revert them first. Nothing was changed.\n\n{listed}",
            dirty.len()
        ));
    }
    for parent in PARENTS {
        if is_symlink(&workspace.join(parent)) {
            return Err(format!(
                "Refusing to link: {parent} is a symlink; a payload link is never created through one"
            ));
        }
    }

    Ok(Checked {
        link_root: opts.link_root.trim_end_matches('/').to_string(),
        name: opts.channel.to_string(),
        channel,
        version,
        states,
        warnings,
    })
}

/// The copy-mode payload a consumer holds that linked mode does not deliver.
#[derive(Debug, Default)]
struct Omitted {
    /// Loom's own copies, which go.
    removed: Vec<String>,
    /// Those the consumer changed, which stay.
    kept: Vec<String>,
}

fn omitted_plan(workspace: &Path, defaults: &Path, channel: &Path) -> Omitted {
    let installed = previously_installed(workspace);
    let dirty: HashSet<String> =
        uncommitted(workspace, &OMITTED.iter().map(|file| file.at).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .collect();
    let mut plan = Omitted::default();
    for file in OMITTED {
        let Ok(held) = fs::read(workspace.join(file.at)) else {
            continue;
        };
        let looms = fs::read(defaults.join(file.from)).is_ok_and(|source| source == held)
            // The version tree keeps its own copy of the guides and the rate card.
            || FILES
                .iter()
                .map(|top| format!(".loom/{}", top.at))
                .any(|at| at == file.at && fs::read(channel.join(file.at.trim_start_matches(".loom/"))).is_ok_and(|source| source == held))
            // Installed by Loom and unchanged in the working tree since: a
            // copy from an earlier release, which a reinstall would overwrite.
            || (installed.contains(file.at) && !dirty.contains(file.at));
        if looms {
            plan.removed.push(file.at.to_string());
        } else {
            plan.kept.push(file.at.to_string());
        }
    }
    plan
}

/// `installed_files` of the install metadata on disk, when it records any.
fn previously_installed(workspace: &Path) -> HashSet<String> {
    let raw = fs::read_to_string(workspace.join(INSTALL_METADATA_PATH)).unwrap_or_default();
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| {
            value
                .get("installed_files")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
        })
        .unwrap_or_default()
}

/// The materialized `.agents/skills/loom-<name>/` files Loom generated
/// (`install_agent_skills`), which the `skills` link now delivers. A file is
/// Loom's only when proven generated by position (#17962): one that merely
/// quotes the marker is the consumer's and stays.
fn marker_skills(workspace: &Path) -> Vec<(PathBuf, String)> {
    let root = workspace.join(SKILLS);
    let mut files = skill_files(workspace);
    files.retain(|(file, _)| {
        let site = crate::agent_skills::MarkerSite::of(&root, file);
        fs::read_to_string(file).is_ok_and(|text| crate::agent_skills::is_generated(&text, site))
    });
    files
}

/// Every file under a `.agents/skills/loom-<name>/` directory, with its
/// repo-relative path.
fn skill_files(workspace: &Path) -> Vec<(PathBuf, String)> {
    let root = workspace.join(SKILLS);
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("loom-")
            || name == "loom"
            || !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir())
        {
            continue;
        }
        let mut files = Vec::new();
        collect_files(&dir, &mut files);
        for file in files {
            let rel =
                format!("{SKILLS}/{}/{}", name, file.strip_prefix(&dir).unwrap_or(&file).display());
            out.push((file, rel));
        }
    }
    out
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            collect_files(&entry.path(), out);
        } else {
            out.push(entry.path());
        }
    }
}

/// `path` is a symlink to exactly `target`, as written.
fn is_link_to(path: &Path, target: &str) -> bool {
    fs::read_link(path).is_ok_and(|t| t.to_string_lossy() == target)
}

/// Create `path` as a symlink to `target`, replacing a symlink already there
/// with one rename so nothing ever sees the path without a link.
fn place_symlink(path: &Path, target: &str) -> Result<(), String> {
    let parent = path.parent().unwrap_or(path);
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    if fs::symlink_metadata(path).is_err() {
        return symlink(target, path)
            .map_err(|e| format!("cannot link {} to {target}: {e}", path.display()));
    }
    let staging = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    symlink(target, &staging)
        .map_err(|e| format!("cannot link {} to {target}: {e}", staging.display()))?;
    if let Err(e) = fs::rename(&staging, path) {
        let _ = fs::remove_file(&staging);
        return Err(format!("cannot move {} onto {}: {e}", staging.display(), path.display()));
    }
    Ok(())
}

/// Copy the subagent stubs a consumer keeps as regular files from the
/// channel's own `agents/` (`layout_version: 1`, the layout doc's decision
/// record): refreshed when the consumer is linked, never by a release.
fn install_agent_stubs(channel: &Path, workspace: &Path, report: &mut Report) {
    let warning = |report: &mut Report, why: String| report.warnings.push(why);
    if is_symlink(&workspace.join(AGENTS)) {
        warning(
            report,
            format!("{AGENTS} is a symlink; the loom-*.md stubs were not copied through it"),
        );
        return;
    }
    let Ok(entries) = fs::read_dir(channel.join("agents")) else {
        warning(
            report,
            format!(
                "host channel {} has no agents/ directory; the loom-*.md stubs were not copied",
                channel.display()
            ),
        );
        return;
    };
    let dir = workspace.join(AGENTS);
    if let Err(e) = fs::create_dir_all(&dir) {
        warning(report, format!("cannot create {}: {e}", dir.display()));
        return;
    }
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("loom-") || !name.ends_with(".md") || !entry.path().is_file() {
            continue;
        }
        // By content: the tree's copy is read-only, and the consumer's file
        // is its own to merge over on a later install.
        let copied =
            fs::read(entry.path()).and_then(|bytes| fs::write(dir.join(entry.file_name()), bytes));
        if let Err(e) = copied {
            warning(report, format!("cannot copy the {AGENTS}/{name} stub: {e}"));
        }
    }
}

/// Wire the project-level guard hooks into `.claude/settings.json`, the same
/// launcher entries `scripts/install/provision-hooks.sh` writes for a copy
/// install. Version-independent (L6): a release changes nothing in here.
fn wire_hooks(workspace: &Path, report: &mut Report) {
    let path = workspace.join(SETTINGS);
    if is_symlink(&path) {
        report
            .warnings
            .push(format!("{SETTINGS} is a symlink and was not written through"));
        return;
    }
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}\n".to_string());
    match wire(&text, |name| workspace.join(".loom/hooks").join(name).is_file()) {
        Wired::Unchanged => {}
        Wired::Changed(text) => match fs::write(&path, text) {
            Ok(()) => report.wired_hooks = true,
            Err(e) => report
                .warnings
                .push(format!("cannot write {SETTINGS}: {e}")),
        },
        Wired::Unusable(why) => {
            report
                .warnings
                .push(format!("{SETTINGS} was left alone: {why}"));
        }
    }
}

/// The linked-mode marker (the `L5` schema of the layout doc), with the
/// `installed_links` record the shell uninstaller and `verify-install.sh`
/// read (#16391): each link's literal target, as `readlink` gives it.
fn write_metadata(workspace: &Path, checked: &Checked) -> Result<(), String> {
    let installed: Vec<Value> = LINKS
        .iter()
        .map(|dir| {
            json!({"path": dir.at, "target": format!("{}/{}", checked.channel.display(), dir.tree)})
        })
        .collect();
    let doc = json!({
        "mode": "linked",
        "link_root": checked.link_root,
        "channel": checked.name,
        "layout_version": LAYOUT_VERSION,
        "min_version": checked.version,
        "links": LINKS.iter().map(|dir| dir.at).collect::<Vec<_>>(),
        "installed_links": installed,
    });
    let mut text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    text.push('\n');
    let path = workspace.join(INSTALL_METADATA_PATH);
    fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Drop `path` from a report that no longer describes it.
fn forget(report: &mut InitReport, path: &str) {
    for list in [
        &mut report.added,
        &mut report.updated,
        &mut report.preserved,
        &mut report.removed,
        &mut report.verification_failures,
    ] {
        list.retain(|entry| entry != path);
    }
}

fn apply(
    workspace: &Path,
    defaults: &Path,
    mode: InstallMode,
    force: bool,
    checked: &Checked,
    plan: &Omitted,
    report: &mut Report,
) -> Result<(), String> {
    for dir in LINKS {
        let path = workspace.join(dir.at);
        if checked.state(dir.at) == State::Copy {
            fs::remove_dir_all(&path)
                .map_err(|e| format!("cannot remove the copy at {}: {e}", path.display()))?;
            report.replaced.push(dir.at.to_string());
        }
        let target = format!("{}/{}", checked.channel.display(), dir.tree);
        if !is_link_to(&path, &target) {
            place_symlink(&path, &target)?;
        }
        report.linked.push(dir.at.to_string());
    }

    // What the consumer-owned pass is about to rewrite, as it is now.
    let omitted: Vec<(&File, Option<Vec<u8>>)> = OMITTED
        .iter()
        .map(|file| (file, fs::read(workspace.join(file.at)).ok()))
        .collect();
    let held_skills: HashSet<String> = marker_skills(workspace)
        .into_iter()
        .map(|(_, rel)| rel)
        .collect();
    // The skill files that are the consumer's now. The pass below overwrites
    // any that merely quotes the marker, after which it would pass for Loom's
    // and be removed, uncommitted edits and all.
    let theirs: Vec<(PathBuf, String, Vec<u8>)> = skill_files(workspace)
        .into_iter()
        .filter(|(file, rel)| {
            !held_skills.contains(rel) && fs::symlink_metadata(file).is_ok_and(|m| m.is_file())
        })
        .map(|(file, rel)| {
            let bytes =
                fs::read(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            Ok((file, rel, bytes))
        })
        .collect::<Result<_, String>>()?;

    let loom = workspace.join(".loom");
    fs::create_dir_all(&loom).map_err(|e| format!("cannot create {}: {e}", loom.display()))?;
    merge_config_file(defaults, &loom, mode, &mut report.init)?;
    install_config_dir_files(defaults, &loom, &mut report.init)?;
    let scaffolded = setup_repository_scaffolding(workspace, defaults, force, &mut report.init);
    // Put back before looking at the result: a pass that failed part-way may
    // already have written over one.
    for (file, rel, before) in theirs {
        if fs::read(&file).ok().as_ref() != Some(&before) {
            fs::write(&file, &before)
                .map_err(|e| format!("cannot restore {}: {e}", file.display()))?;
            forget(&mut report.init, &rel);
        }
    }
    scaffolded.map_err(|e| format!("cannot write the consumer-owned files: {e}"))?;
    update_gitignore(workspace)?;

    for (file, before) in omitted {
        let path = workspace.join(file.at);
        let looms = before.is_none() || plan.removed.contains(&file.at.to_string());
        if looms {
            // A copy Loom made, or one this pass just wrote: the channel
            // delivers it now. Only the first kind is something the consumer
            // held, so only that one is reported.
            match fs::remove_file(&path) {
                Ok(()) if before.is_some() => report.removed.push(file.at.to_string()),
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => report
                    .warnings
                    .push(format!("cannot remove {}: {e}", path.display())),
            }
        } else if fs::read(&path).ok() != before {
            // The consumer's own file: back exactly as it was.
            fs::write(&path, before.unwrap_or_default())
                .map_err(|e| format!("cannot restore {}: {e}", path.display()))?;
        }
        forget(&mut report.init, file.at);
    }
    report.kept.extend(plan.kept.iter().cloned());

    for (file, rel) in marker_skills(workspace) {
        fs::remove_file(&file).map_err(|e| format!("cannot remove {}: {e}", file.display()))?;
        forget(&mut report.init, &rel);
        if held_skills.contains(&rel) {
            report.removed.push(rel);
        }
    }
    remove_emptied_skill_dirs(workspace);

    let sidecar = workspace.join(SOURCE_SIDECAR);
    if sidecar.is_file() {
        match fs::remove_file(&sidecar) {
            Ok(()) => report.removed.push(SOURCE_SIDECAR.to_string()),
            Err(e) => report
                .warnings
                .push(format!("cannot remove {SOURCE_SIDECAR}: {e}")),
        }
    }

    install_agent_stubs(&checked.channel, workspace, report);
    wire_hooks(workspace, report);
    write_metadata(workspace, checked)?;
    generate_manifest(workspace);
    report.init.linked = LINKS.iter().map(|dir| dir.at.to_string()).collect();
    Ok(())
}

/// The `.agents/skills/loom-<name>/` directories Loom generated, left empty
/// once their marker files (including `references/*.md`) are gone.
fn remove_emptied_skill_dirs(workspace: &Path) {
    let Ok(entries) = fs::read_dir(workspace.join(SKILLS)) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let is_loom_skill_dir = dir
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("loom-"))
            && fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir());
        if !is_loom_skill_dir {
            continue;
        }
        let refs = dir.join("references");
        if fs::symlink_metadata(&refs).is_ok_and(|meta| meta.is_dir())
            && fs::read_dir(&refs).is_ok_and(|mut inner| inner.next().is_none())
        {
            let _ = fs::remove_dir(&refs);
        }
        if fs::read_dir(&dir).is_ok_and(|mut inner| inner.next().is_none()) {
            let _ = fs::remove_dir(&dir);
        }
    }
}

/// Link `workspace` into the host channel, or re-assert the links of a
/// consumer that is already linked. Everything is checked first; a refusal
/// or a failed check leaves the workspace exactly as it was.
///
/// # Errors
///
/// A refusal from [`check`], or a write failed after the checks.
pub(crate) fn install(
    workspace: &Path,
    defaults: &Path,
    mode: InstallMode,
    force: bool,
    opts: &Options<'_>,
) -> Result<Report, String> {
    let checked = check(workspace, defaults, opts)?;
    let plan = omitted_plan(workspace, defaults, &checked.channel);
    let mut report = Report {
        link_root: opts.link_root.trim_end_matches('/').to_string(),
        channel: opts.channel.to_string(),
        version: checked.version.clone(),
        dry_run: opts.dry_run,
        warnings: checked.warnings.clone(),
        ..Report::default()
    };
    if opts.dry_run {
        report.linked = LINKS.iter().map(|dir| dir.at.to_string()).collect();
        report.replaced = LINKS
            .iter()
            .filter(|dir| checked.state(dir.at) == State::Copy)
            .map(|dir| dir.at.to_string())
            .collect();
        report.removed = plan.removed;
        report.kept = plan.kept;
        return Ok(report);
    }
    apply(workspace, defaults, mode, force, &checked, &plan, &mut report)?;
    Ok(report)
}

/// The workspace's linked-consumer record, when it is one (the one predicate
/// every phase shares, #16389).
pub(crate) fn linked_consumer(workspace: &Path) -> Option<LinkedInstall> {
    let raw = fs::read_to_string(workspace.join(INSTALL_METADATA_PATH)).ok()?;
    LinkedInstall::from_metadata(&raw)
}

/// `init --link`: [`install`] over a workspace that may hold no Loom yet.
///
/// The consumer-owned files are seeded from `defaults_path` when that is a
/// directory, and otherwise from the payload embedded in this binary — never
/// from a machine-level mirror, which may be another release's.
///
/// # Errors
///
/// The workspace is not a git repository, the payload does not unpack, or
/// [`install`] refuses or fails.
pub(crate) fn link(
    workspace_path: &str,
    defaults_path: &str,
    mode: InstallMode,
    force: bool,
    opts: &Options<'_>,
) -> Result<Report, String> {
    crate::init::git::validate_git_repository(workspace_path)?;
    let workspace = Path::new(workspace_path);
    let given = Path::new(defaults_path);
    if given.is_dir() {
        return install(workspace, given, mode, force, opts);
    }
    let payload = Payload::embedded().map_err(|e| {
        format!(
            "{defaults_path} is not a defaults/ tree, and this binary's embedded payload does \
             not unpack: {e:#}"
        )
    })?;
    install(workspace, payload.defaults(), mode, force, opts)
}
