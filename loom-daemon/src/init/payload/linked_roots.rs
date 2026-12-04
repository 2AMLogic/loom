//! Resync roots reached through a symlinked directory (#11426).
//!
//! A repo may commit a directory above a payload root as a symlink: miniset
//! links `.claude/commands -> ../.agents/commands`, so Loom's commands root
//! `.claude/commands/loom` physically lives at `.agents/commands/loom`.
//! Writing and staging the root by its logical path would make `git add`
//! fail ("pathspec ... is beyond a symbolic link"), and skipping it would
//! leave Loom's role prompts there stale for good.
//!
//! So each root is located first:
//! * no symlinked directory above it: resynced as is;
//! * the link resolves **inside** the repo: resynced at the resolved real
//!   path, so every write and every staged path is a real one and the link
//!   itself is left alone;
//! * the link points **outside** the repo, dangles, loops, or resolves onto
//!   another root: skipped, reported once per root, and, for a payload tree
//!   (`.loom`, `.claude/commands/loom`), the install stamp is held back (see
//!   [`super::apply`]), so `loom_version` never claims prompts it could not
//!   write are current.
//!
//! # Linked installs
//!
//! A linked consumer is the opposite case, and is recognised before any root
//! is located (#16389, #16392). Every managed directory is a symlink the
//! consumer committed on purpose, pointing out of the repo into the host's
//! version tree (`<link_root>/loom/<channel>/`), and its
//! `.loom/install-metadata.json` says so: `"mode": "linked"` is the one
//! predicate every phase shares ([`LinkedInstall::from_metadata`]). Nothing
//! under those links is the repo's to resync, since the files are the host's,
//! installed as one unit with the daemon. A pass that diffed anyway would
//! commit the copy-mode files linked mode omits and stamp copy-mode versions
//! into the marker, which then go stale against the daemon's floor however
//! current the channel is. What is checked instead is that the layout is
//! intact ([`LinkedInstall::drift`]): a link that is a real directory (a
//! partially linked consumer), missing, dangling or pointing outside the
//! channel is named, never written over.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The most links followed for one root before it is called a loop.
const MAX_HOPS: usize = 8;

/// Where one resync root lives in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootPath {
    /// No directory above it is a symlink.
    Direct,
    /// A directory above it is a symlink resolving inside the repo; the root
    /// is resynced at this repo-relative real path.
    InRepo(String),
    /// A directory above it is a symlink that cannot be resynced through:
    /// `link` is the symlinked directory, `why` says where it points.
    Unreachable { link: String, why: String },
}

/// Locate `rel` in `dest`, following every symlinked directory above it.
pub(crate) fn locate(dest: &Path, rel: &str) -> RootPath {
    let mut cur = rel.to_string();
    let mut hops = 0;
    loop {
        let Some(link) = first_linked_ancestor(dest, &cur) else {
            return if hops == 0 {
                RootPath::Direct
            } else {
                RootPath::InRepo(cur)
            };
        };
        hops += 1;
        let unreachable = |why: String| RootPath::Unreachable {
            link: link.clone(),
            why,
        };
        if hops > MAX_HOPS {
            return unreachable("a symlink loop".to_string());
        }
        let Ok(target) = fs::read_link(dest.join(&link)) else {
            return unreachable("an unreadable symlink".to_string());
        };
        let Some(real) = resolve(dest, &link, &target) else {
            return unreachable(format!("a symlink to {} (outside the repo)", target.display()));
        };
        if fs::symlink_metadata(dest.join(&real)).is_err() {
            return unreachable(format!("a dangling symlink to {}", target.display()));
        }
        let rest = cur.strip_prefix(link.as_str()).unwrap_or_default();
        cur = format!("{real}{rest}");
    }
}

/// The shallowest directory strictly above `rel` that is a symlink in `dest`.
fn first_linked_ancestor(dest: &Path, rel: &str) -> Option<String> {
    let mut ancestors: Vec<&Path> = Path::new(rel)
        .ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .collect();
    ancestors.reverse();
    ancestors
        .into_iter()
        .find(|dir| fs::symlink_metadata(dest.join(dir)).is_ok_and(|m| m.file_type().is_symlink()))
        .map(|dir| dir.to_string_lossy().into_owned())
}

/// The repo-relative path the symlink at `link` (repo-relative) points to,
/// or `None` when it leaves the repo. Relative targets are resolved
/// lexically from the link's own directory; an absolute one counts only when
/// it lies under the repo's canonical path.
fn resolve(dest: &Path, link: &str, target: &Path) -> Option<String> {
    if target.is_absolute() {
        let root = dest.canonicalize().ok()?;
        let real = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        return real
            .strip_prefix(&root)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty());
    }
    let mut parts: Vec<String> = Path::new(link)
        .parent()
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    for component in target.components() {
        match component {
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The repo-relative path of a symlink's target, resolved as [`resolve`]
/// does but from a link and target read out of git rather than a
/// filesystem: `None` when it leaves the repo or is absolute. For the
/// default-branch export (`fleet_sync::workspace_resync`), which must ship
/// the link and its in-repo target so a diff there sees what a resync sees.
pub(crate) fn resolve_relative(link: &str, target: &str) -> Option<String> {
    let target = PathBuf::from(target);
    if target.is_absolute() {
        return None;
    }
    resolve(Path::new("/"), link, &target)
}

/// `path` is `root` or lies under it.
pub(crate) fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A linked consumer's layout, read from its `.loom/install-metadata.json`
/// (the linked-mode schema of `docs/design/linked-install-mode.md`, #16389).
///
/// A missing or malformed field is read as its default rather than refused,
/// so a broken marker is still recognised as linked (and never resynced) and
/// [`Self::drift`] can name what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkedInstall {
    /// The host directory the links traverse, as written.
    pub(crate) link_root: String,
    /// The host channel the links traverse (`stable`, `canary`).
    pub(crate) channel: String,
    /// The consumer's symlink layout version, when it records a valid one.
    pub(crate) layout_version: Option<u64>,
    /// The committed directory symlinks Loom owns in the consumer.
    pub(crate) links: Vec<String>,
}

impl LinkedInstall {
    /// The linked-consumer predicate (#16389): `Some` when `raw`, an
    /// `install-metadata.json`, is a JSON object whose `"mode"` is
    /// `"linked"`.
    ///
    /// `None` is a copy consumer: no `mode`, any other value, or text that
    /// does not parse (the gate refuses that on its own). Every code path
    /// that handles a copy consumer is taken unchanged.
    pub(crate) fn from_metadata(raw: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        if value.get("mode")?.as_str()? != "linked" {
            return None;
        }
        let text = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(Self {
            link_root: text("link_root"),
            channel: text("channel"),
            layout_version: value
                .get("layout_version")
                .and_then(serde_json::Value::as_u64),
            links: value
                .get("links")
                .and_then(serde_json::Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// The channel directory the links must point into,
    /// `<link_root>/loom/<channel>/`, ending in a slash so a prefix match is
    /// a whole path component. `None` when `link_root` is not absolute or
    /// `channel` is not one plain directory name ([`Self::metadata_problems`]
    /// says so): a marker must not aim the host at an arbitrary path.
    pub(crate) fn channel_dir(&self) -> Option<String> {
        if !self.link_root.starts_with('/') || !is_component(&self.channel) {
            return None;
        }
        Some(format!("{}/loom/{}/", self.link_root.trim_end_matches('/'), self.channel))
    }

    /// What is wrong with the marker itself, whatever the host and the tree
    /// hold: empty when it is well formed.
    pub(crate) fn metadata_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.links.is_empty() {
            problems.push("links is missing or empty".to_string());
        }
        if self.layout_version.is_none() {
            problems.push("layout_version is missing or not a non-negative integer".to_string());
        }
        if self.channel_dir().is_none() {
            problems.push(format!(
                "link_root {:?} is not absolute, or channel {:?} is not a directory name",
                self.link_root, self.channel
            ));
        }
        problems
    }

    /// The `layout_version` of the host channel the links point into
    /// (`<link_root>/loom/<channel>/layout_version`): `None` when it cannot
    /// be read or is not a non-negative integer, so the layout cannot be
    /// confirmed against this host.
    pub(crate) fn host_layout_version(&self) -> Option<u64> {
        let dir = self.channel_dir()?;
        let raw = fs::read_to_string(format!("{dir}layout_version")).ok()?;
        raw.trim().parse().ok()
    }

    /// What is wrong with the layout, with `seen` describing each link where
    /// a resync looks for it (a checkout, or a commit's tree) and this host's
    /// channel: empty when every link is a symlink into the channel that
    /// resolves, and the channel has this consumer's `layout_version`.
    ///
    /// A real directory at a link is the partially linked consumer: that
    /// root was copied, not linked. It is named here, and the caller refuses
    /// the resync rather than overwrite either.
    pub(crate) fn drift(&self, seen: &dyn Fn(&str) -> io::Result<LinkSeen>) -> Vec<String> {
        let mut problems = self.metadata_problems();
        let channel = self.channel_dir();
        for link in &self.links {
            match seen(link) {
                Err(e) => problems.push(format!("{link} cannot be read: {e}")),
                Ok(LinkSeen::Missing) => problems.push(format!("{link} is missing")),
                Ok(LinkSeen::Dir) => {
                    problems.push(format!("{link} is a real directory, not a symlink"));
                }
                Ok(LinkSeen::File) => {
                    problems.push(format!("{link} is a regular file, not a symlink"));
                }
                Ok(LinkSeen::Symlink { target, dangling }) => {
                    // Without a channel to check against, the marker itself
                    // is what is wrong, and `metadata_problems` said so.
                    let Some(channel) = &channel else {
                        continue;
                    };
                    if !target.starts_with(channel.as_str()) {
                        problems.push(format!(
                            "{link} points at {target}, outside {}",
                            channel.trim_end_matches('/')
                        ));
                    } else if dangling {
                        problems.push(format!("{link} dangles: {target} is not on this host"));
                    }
                }
            }
        }
        if let Some(consumer) = self.layout_version {
            // Without a channel to check against, the marker itself is what
            // is wrong, and `metadata_problems` said so.
            if let Some(dir) = channel.as_deref() {
                match self.host_layout_version() {
                    Some(host) if host == consumer => {}
                    Some(host) => problems.push(format!(
                        "layout_version {consumer} differs from the host channel's {host}; run \
                         install.sh --link"
                    )),
                    None => problems.push(format!(
                        "the host channel's layout_version at {dir}layout_version cannot be read"
                    )),
                }
            }
        }
        problems
    }
}

/// What a `links` entry is where a resync looks for it: in a checkout
/// ([`seen_on_disk`]) or in a commit's tree (`fleet_sync::workspace_resync`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkSeen {
    /// A symlink to this target, as written. `dangling` when the target is
    /// not on this host.
    Symlink {
        /// The target path, as the symlink records it.
        target: String,
        /// The target does not resolve.
        dangling: bool,
    },
    /// A real directory: the root was copied, not linked.
    Dir,
    /// A regular file.
    File,
    /// Nothing at the path.
    Missing,
}

/// [`LinkSeen`] for each of a checkout's links under `dest`.
pub(crate) fn seen_on_disk(dest: &Path) -> impl Fn(&str) -> io::Result<LinkSeen> + '_ {
    move |rel| {
        let path = dest.join(rel);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LinkSeen::Missing),
            Err(e) => return Err(e),
        };
        Ok(if meta.file_type().is_symlink() {
            LinkSeen::Symlink {
                target: fs::read_link(&path)?.to_string_lossy().into_owned(),
                dangling: fs::metadata(&path).is_err(),
            }
        } else if meta.is_dir() {
            LinkSeen::Dir
        } else {
            LinkSeen::File
        })
    }
}

/// `s` names one directory: not empty, `.` or `..`, and with no separator.
fn is_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\0')
}

#[cfg(test)]
#[path = "linked_roots_tests.rs"]
mod tests;
