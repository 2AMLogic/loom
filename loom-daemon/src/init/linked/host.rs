//! The host side of linked install mode (#16399): the immutable version tree
//! under `<link-root>/loom/versions/<version>/` and the channel symlinks
//! beside it.
//!
//! A version tree is this binary's embedded payload next to a copy of the
//! binary itself, so a channel move switches the daemon and every script,
//! hook and prompt a linked consumer runs as one unit. The tree is written
//! once: a second install of the same version verifies it byte for byte and
//! reports it unchanged, or refuses. A channel pointer moves with one
//! `rename(2)`, and naming the previous version moves it back.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::{in_version_tree, version, AGENTS, CHANNELS, FILES, LAYOUT_VERSION, LINKS};
use crate::init::payload::Payload;
use crate::init::scaffolding::load_internal_skip_list;

const DAEMON: &str = "libexec/loom-daemon";

#[derive(Debug)]
pub(crate) struct InstallReport {
    pub(crate) version: String,
    pub(crate) tree: PathBuf,
    pub(crate) files: usize,
    /// Whether this run wrote `versions/<version>/`. False when the tree was
    /// already there, byte-identical, and for a dry run.
    pub(crate) installed: bool,
    pub(crate) dry_run: bool,
    /// The tree was already there, byte-identical; nothing of it was written.
    pub(crate) already_installed: bool,
    /// The channel this run actually moved onto the version (never on a dry run).
    pub(crate) activated: Option<String>,
    /// What `--channel` came to, or `None` without the flag: moved, already
    /// there, or (dry run) planned.
    pub(crate) activation: Option<Activation>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Activation {
    Moved,
    Unchanged,
    Planned,
}

#[derive(Debug)]
pub(crate) struct ActivateReport {
    pub(crate) version: String,
    pub(crate) channel: String,
    /// Where the channel pointed before, when it pointed anywhere.
    pub(crate) from: Option<String>,
    pub(crate) activation: Activation,
}

#[derive(Debug)]
pub(crate) struct InstalledVersion {
    pub(crate) version: String,
    pub(crate) channels: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct PruneReport {
    pub(crate) removed: Vec<String>,
    /// Versions a channel names: never removed.
    pub(crate) kept: Vec<String>,
    pub(crate) dry_run: bool,
}

struct Host {
    root: PathBuf,
    loom: PathBuf,
    versions: PathBuf,
}

impl Host {
    fn new(link_root: &Path) -> Result<Self> {
        if !link_root.is_absolute() {
            bail!(
                "link root {} must be an absolute path: consumer symlinks commit it as written",
                link_root.display()
            );
        }
        let root: PathBuf = link_root.components().collect();
        Ok(Self {
            loom: root.join("loom"),
            versions: root.join("loom").join("versions"),
            root,
        })
    }

    fn handover(&self) -> String {
        format!(
            "an administrator can hand it over with:\n  sudo chown -R \"$(id -un)\" {}",
            self.root.display()
        )
    }

    fn check_root(&self) -> Result<()> {
        let meta = fs::metadata(&self.root).with_context(|| {
            format!(
                "link root {} does not exist. Creating it is a one-time machine administration \
                 step and no Loom command uses sudo; run:\n  sudo mkdir -p -m 0755 {} && sudo \
                 chown -R \"$(id -un)\" {}",
                self.root.display(),
                self.root.display(),
                self.root.display()
            )
        })?;
        if !meta.is_dir() {
            bail!("link root {} is not a directory", self.root.display());
        }
        Ok(())
    }

    fn ensure_writable(&self) -> Result<()> {
        self.check_root()?;
        fs::create_dir_all(&self.versions)
            .with_context(|| format!("cannot create {}", self.versions.display()))?;
        if !writable(&self.versions) {
            bail!("{} is not writable by this user; {}", self.versions.display(), self.handover());
        }
        Ok(())
    }

    fn check_writable(&self) -> Result<()> {
        self.check_root()?;
        let dir = if self.versions.exists() {
            &self.versions
        } else {
            &self.root
        };
        if !writable(dir) {
            bail!("{} is not writable by this user; {}", dir.display(), self.handover());
        }
        Ok(())
    }
}

fn writable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `access` only reads the NUL-terminated path string.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

fn is_exec(meta: &fs::Metadata) -> bool {
    meta.permissions().mode() & 0o111 != 0
}

fn is_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/')
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse().unwrap_or(0))
        .collect()
}

#[derive(PartialEq, Eq)]
struct Entry {
    len: u64,
    exec: bool,
    digest: Vec<u8>,
}

struct Hasher(Sha256);

impl io::Write for Hasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn digest_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Hasher(Sha256::new());
    io::copy(&mut file, &mut hasher)?;
    Ok(hasher.0.finalize().to_vec())
}

fn index_tree(root: &Path) -> Result<BTreeMap<String, Entry>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Entry>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if meta.is_dir() {
                walk(&path, root, out)?;
                continue;
            }
            let entry = if meta.is_file() {
                Entry {
                    len: meta.len(),
                    exec: is_exec(&meta),
                    digest: digest_file(&path)?,
                }
            } else {
                Entry {
                    len: 0,
                    exec: false,
                    digest: Sha256::digest(
                        format!("not a regular file: {}", path.display()).as_bytes(),
                    )
                    .to_vec(),
                }
            };
            out.insert(rel, entry);
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out).with_context(|| format!("read {}", root.display()))?;
    Ok(out)
}

fn tree_diff(expected: &Path, actual: &Path) -> Result<Vec<String>> {
    let expected = index_tree(expected)?;
    let actual = index_tree(actual)?;
    let mut diff: Vec<String> = expected
        .keys()
        .chain(actual.keys())
        .filter(|rel| expected.get(*rel) != actual.get(*rel))
        .cloned()
        .collect();
    diff.sort();
    diff.dedup();
    Ok(diff)
}

/// Set the mode of every directory and file under `root`, `root` included.
/// A directory is listed before its own mode changes.
fn for_each_entry(root: &Path, mode: &dyn Fn(&fs::Metadata) -> u32) -> Result<()> {
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode(&meta)))?;
            }
        }
        let meta = fs::symlink_metadata(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode(&meta)))?;
    }
    Ok(())
}

fn strip_write_bits(root: &Path) -> Result<()> {
    for_each_entry(root, &|meta| {
        if meta.is_dir() || is_exec(meta) {
            0o555
        } else {
            0o444
        }
    })
    .with_context(|| format!("make {} read-only", root.display()))
}

fn make_writable(root: &Path) -> Result<()> {
    for_each_entry(root, &|meta| {
        if meta.is_dir() || is_exec(meta) {
            0o755
        } else {
            0o644
        }
    })
    .with_context(|| format!("make {} writable", root.display()))
}

/// Copy `src` to `dst`, resolving symlinks to their content: a version tree
/// holds files, never links (`defaults/roles/*.md` point into
/// `defaults/.claude/commands/loom/` and would dangle inside it).
fn copy_resolving(
    src: &Path,
    dst: &Path,
    under: &str,
    keep: &dyn Fn(&str) -> bool,
) -> Result<usize> {
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    let mut files = 0;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let rel = Path::new(under).join(&name).to_string_lossy().into_owned();
        if !keep(&rel) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let meta = fs::metadata(&from).with_context(|| format!("inspect {}", from.display()))?;
        if meta.is_dir() {
            files += copy_resolving(&from, &to, &rel, keep)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
            files += 1;
        }
    }
    Ok(files)
}

fn build_tree(defaults: &Path, daemon: &Path, dest: &Path, version: &str) -> Result<usize> {
    fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    fs::write(dest.join("VERSION"), format!("{version}\n"))
        .with_context(|| format!("write {}", dest.join("VERSION").display()))?;
    fs::write(dest.join("layout_version"), format!("{LAYOUT_VERSION}\n"))
        .with_context(|| format!("write {}", dest.join("layout_version").display()))?;
    let skip = load_internal_skip_list(defaults);
    let daemon_dst = dest.join(DAEMON);
    fs::create_dir_all(daemon_dst.parent().unwrap_or(dest))?;
    fs::copy(daemon, &daemon_dst)
        .with_context(|| format!("copy {} to {}", daemon.display(), daemon_dst.display()))?;
    let mut files = 3;
    for dir in LINKS {
        files += copy_resolving(&defaults.join(dir.from), &dest.join(dir.tree), "", &|rel| {
            in_version_tree(dir, rel, &skip)
        })?;
    }
    files += copy_resolving(&defaults.join(AGENTS.from), &dest.join(AGENTS.at), "", &|_rel| true)?;
    for file in FILES {
        let to = dest.join(file.at);
        fs::copy(defaults.join(file.from), &to)
            .with_context(|| format!("copy {} to {}", file.from, to.display()))?;
        files += 1;
    }
    Ok(files)
}

fn staged(installed: &[InstalledVersion]) -> String {
    let names: Vec<&str> = installed.iter().map(|v| v.version.as_str()).collect();
    if names.is_empty() {
        "no version is installed under this link root".to_string()
    } else {
        format!("installed versions: {}", names.join(", "))
    }
}

/// Write this binary's payload, and the binary itself, into
/// `<link-root>/loom/versions/<version>/`, and point `channel` at it when one
/// is named. A tree that is already there is verified, never rewritten.
///
/// # Errors
///
/// The link root is missing or not writable, the version tree exists and
/// differs from this release, or a channel cannot move.
pub(crate) fn install(
    link_root: &Path,
    channel: Option<&str>,
    dry_run: bool,
) -> Result<InstallReport> {
    let daemon = std::env::current_exe().context("locate the running loom-daemon")?;
    let payload = Payload::embedded()?;
    install_tree(link_root, &version(), payload.defaults(), &daemon, channel, dry_run)
}

/// [`install`] for an explicit release: `version` names the tree, `defaults`
/// is the payload and `daemon` the binary staged as `libexec/loom-daemon`.
///
/// # Errors
///
/// Same as [`install`].
pub(crate) fn install_tree(
    link_root: &Path,
    version: &str,
    defaults: &Path,
    daemon: &Path,
    channel: Option<&str>,
    dry_run: bool,
) -> Result<InstallReport> {
    if let Some(name) = channel {
        super::validate_channel(name)?;
    }
    if !is_component(version) {
        bail!("invalid version {version:?}: expected one directory name");
    }
    let host = Host::new(link_root)?;
    let tree = host.versions.join(version);
    let exists = match fs::symlink_metadata(&tree) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => bail!(
            "{} exists and is not a directory; a version tree is never replaced",
            tree.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("inspect {}", tree.display())),
    };
    match (dry_run, exists) {
        (true, true) => {}
        (true, false) => host.check_writable()?,
        (false, _) => host.ensure_writable()?,
    }

    if dry_run || exists {
        // A plan or a verification is built away from the link root, which
        // neither of them writes under.
        let staging = tempfile::Builder::new()
            .prefix("loom-linked-stage-")
            .tempdir()
            .context("create a staging dir")?;
        let files = build_tree(defaults, daemon, staging.path(), version)?;
        if !exists {
            return Ok(InstallReport {
                version: version.to_string(),
                tree,
                files,
                installed: false,
                dry_run: true,
                already_installed: false,
                activated: None,
                activation: channel.map(|_| Activation::Planned),
            });
        }
        let diff = tree_diff(staging.path(), &tree)?;
        if !diff.is_empty() {
            bail!(
                "{} is already installed and differs from this release in {} file(s): {}. A \
                 version tree is never modified in place; sessions may be running from it. Remove \
                 it with `loom-daemon linked-install prune` once no channel points at it, or \
                 install this build under its own version.",
                tree.display(),
                diff.len(),
                diff.iter().take(10).cloned().collect::<Vec<_>>().join(", ")
            );
        }
        // A verified tree still honours `--channel`: the documented two-step
        // flow installs first and activates later. A dry run only plans it.
        let (activated, activation) = match channel {
            Some(name) => {
                let outcome = activate_at(&host, version, name, dry_run)?;
                let moved = (outcome.activation == Activation::Moved).then(|| name.to_string());
                (moved, Some(outcome.activation))
            }
            None => (None, None),
        };
        return Ok(InstallReport {
            version: version.to_string(),
            tree,
            files,
            installed: false,
            dry_run,
            already_installed: true,
            activated,
            activation,
        });
    }

    // Built in a sibling directory and renamed into place, so a consumer
    // following a channel never sees a half-written tree.
    let staging = host
        .versions
        .join(format!(".stage-{version}-{}", std::process::id()));
    let files = match build_tree(defaults, daemon, &staging, version) {
        Ok(files) => files,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    strip_write_bits(&staging)?;
    if let Err(e) = fs::rename(&staging, &tree) {
        let _ = make_writable(&staging);
        let _ = fs::remove_dir_all(&staging);
        return Err(e).with_context(|| format!("move the staged tree onto {}", tree.display()));
    }
    let (activated, activation) = match channel {
        Some(name) => {
            let outcome = activate_at(&host, version, name, false)?;
            (Some(name.to_string()), Some(outcome.activation))
        }
        None => (None, None),
    };
    Ok(InstallReport {
        version: version.to_string(),
        tree,
        files,
        installed: true,
        dry_run: false,
        already_installed: false,
        activated,
        activation,
    })
}

/// Point `channel` at an installed `version`: a sibling symlink renamed onto
/// the pointer, so a consumer never sees a channel without a version.
///
/// # Errors
///
/// The version is not installed, the pointer is not a symlink, or the rename
/// fails; nothing is changed then.
pub(crate) fn activate(
    link_root: &Path,
    version: &str,
    channel: &str,
    dry_run: bool,
) -> Result<ActivateReport> {
    super::validate_channel(channel)?;
    activate_at(&Host::new(link_root)?, version, channel, dry_run)
}

fn activate_at(host: &Host, version: &str, channel: &str, dry_run: bool) -> Result<ActivateReport> {
    if !is_component(version) {
        bail!("invalid version {version:?}");
    }
    if !fs::symlink_metadata(host.versions.join(version)).is_ok_and(|meta| meta.is_dir()) {
        bail!(
            "version {version} is not installed under {}; {}. Nothing was changed.",
            host.versions.display(),
            staged(&list(host.root.as_path())?)
        );
    }
    let pointer = host.loom.join(channel);
    let target = format!("versions/{version}");
    let from = match fs::symlink_metadata(&pointer) {
        Ok(meta) if meta.file_type().is_symlink() => Some(
            fs::read_link(&pointer)
                .with_context(|| format!("read {}", pointer.display()))?
                .to_string_lossy()
                .into_owned(),
        ),
        Ok(_) => bail!(
            "{} is a real path, not a channel symlink; refusing to replace it",
            pointer.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("inspect {}", pointer.display())),
    };
    let report = |activation| ActivateReport {
        version: version.to_string(),
        channel: channel.to_string(),
        from: from.clone(),
        activation,
    };
    if from.as_deref() == Some(target.as_str()) {
        return Ok(report(Activation::Unchanged));
    }
    if dry_run {
        return Ok(report(Activation::Planned));
    }
    let staging = host
        .loom
        .join(format!(".{channel}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&staging);
    symlink(&target, &staging).with_context(|| format!("create {}", staging.display()))?;
    if let Err(e) = fs::rename(&staging, &pointer) {
        let _ = fs::remove_file(&staging);
        return Err(e)
            .with_context(|| format!("move {} onto {}", staging.display(), pointer.display()));
    }
    Ok(report(Activation::Moved))
}

/// Every installed version, oldest first, with the channels pointing at it.
///
/// # Errors
///
/// The link root does not exist or cannot be read.
pub(crate) fn list(link_root: &Path) -> Result<Vec<InstalledVersion>> {
    let host = Host::new(link_root)?;
    host.check_root()?;
    let mut installed: BTreeMap<String, InstalledVersion> = BTreeMap::new();
    match fs::read_dir(&host.versions) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", host.versions.display())),
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let meta = fs::symlink_metadata(entry.path())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if meta.is_dir() && !name.starts_with('.') {
                    installed.insert(
                        name.clone(),
                        InstalledVersion {
                            version: name,
                            channels: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    for name in CHANNELS {
        let Ok(target) = fs::read_link(host.loom.join(name)) else {
            continue;
        };
        let target = target.to_string_lossy();
        let Some(named) = target.strip_prefix("versions/") else {
            continue;
        };
        if let Some(version) = installed.get_mut(named) {
            version.channels.push((*name).to_string());
        }
    }
    let mut versions: Vec<InstalledVersion> = installed.into_values().collect();
    versions.sort_by_key(|v| version_key(&v.version));
    Ok(versions)
}

/// Remove every installed version no channel points at. A version any symlink
/// under `<link-root>/loom/` names is kept, whatever that symlink is called.
///
/// # Errors
///
/// The link root does not exist or cannot be read, or a tree cannot be removed.
pub(crate) fn prune(link_root: &Path, dry_run: bool) -> Result<PruneReport> {
    let host = Host::new(link_root)?;
    host.check_root()?;
    let mut report = PruneReport {
        removed: Vec::new(),
        kept: Vec::new(),
        dry_run,
    };
    let mut referenced = BTreeSet::new();
    match fs::read_dir(&host.loom) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e).with_context(|| format!("read {}", host.loom.display())),
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                if !fs::symlink_metadata(&path)?.file_type().is_symlink() {
                    continue;
                }
                if let Ok(target) = fs::read_link(&path) {
                    if let Some(named) = target.to_string_lossy().strip_prefix("versions/") {
                        referenced.insert(named.to_string());
                    }
                }
            }
        }
    }
    for installed in list(link_root)? {
        if referenced.contains(&installed.version) {
            report.kept.push(installed.version);
            continue;
        }
        if !dry_run {
            let tree = host.versions.join(&installed.version);
            make_writable(&tree)?;
            fs::remove_dir_all(&tree).with_context(|| format!("remove {}", tree.display()))?;
        }
        report.removed.push(installed.version);
    }
    Ok(report)
}
