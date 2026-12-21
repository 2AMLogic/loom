//! Linked install mode (#16387, #16399): Loom's payload is installed once per
//! machine and a consumer repository commits directory symlinks into it.
//!
//! `docs/design/linked-install-mode.md` is the normative layout. This module
//! is its implementation, in two halves:
//!
//! * [`host`]: `<link-root>/loom/versions/<version>/` holds this binary's
//!   embedded payload next to a copy of the binary itself, and the `stable` /
//!   `canary` channel symlinks beside it (`loom-daemon linked-install
//!   install|activate|list|prune`).
//! * [`consumer`]: the committed directory symlinks, the consumer-owned
//!   files and the linked-mode `install-metadata.json` (`loom-daemon init
//!   --link`).
//!
//! Copy mode is the default and does not change. Nothing here runs unless the
//! operator asks for linked mode, or the workspace already is a linked
//! consumer; then [`super::initialize_workspace_with_mode`] either re-links
//! (`--link`) or, under `--force`, switches the consumer back to a copy
//! install instead of copying a payload in beside the links.

pub(crate) mod consumer;
pub(crate) mod host;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Result};

/// The consumer symlink layout this daemon installs, writes into the host
/// tree and accepts from a host channel.
pub(crate) const LAYOUT_VERSION: u64 = 1;

/// `<link-root>` unless the operator names another one.
pub(crate) const DEFAULT_LINK_ROOT: &str = "/opt/2amlogic";

/// The channels a host may point at an installed version.
pub(crate) const CHANNELS: &[&str] = &["stable", "canary"];

/// One directory of the layout: linked at `at` in a consumer, held at `tree`
/// in a version tree, built from `from` under `defaults/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Dir {
    pub(crate) at: &'static str,
    pub(crate) tree: &'static str,
    pub(crate) from: &'static str,
}

/// One file: `at`, holding a copy of `from` under `defaults/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct File {
    pub(crate) at: &'static str,
    pub(crate) from: &'static str,
}

/// The committed directory symlinks of `layout_version: 1`, in the order the
/// layout doc's table lists them.
pub(crate) const LINKS: &[Dir] = &[
    Dir {
        at: ".loom/scripts",
        tree: "scripts",
        from: "scripts",
    },
    Dir {
        at: ".loom/roles",
        tree: "roles",
        from: "roles",
    },
    Dir {
        at: ".loom/docs",
        tree: "docs",
        from: "docs",
    },
    Dir {
        at: ".loom/runtimes",
        tree: "runtimes",
        from: "runtimes",
    },
    Dir {
        at: ".loom/bin",
        tree: "bin",
        from: ".loom/bin",
    },
    Dir {
        at: ".loom/hooks",
        tree: "hooks",
        from: "hooks",
    },
    Dir {
        at: ".claude/commands/loom",
        tree: "commands/loom",
        from: ".claude/commands/loom",
    },
    Dir {
        at: ".agents/skills/loom",
        tree: "skills",
        from: ".agents/skills",
    },
];

/// The files at the top of the version tree: the guides (#16398) and the rate
/// card.
pub(crate) const FILES: &[File] = &[
    File {
        at: "CLAUDE.md",
        from: ".loom/CLAUDE.md",
    },
    File {
        at: "AGENTS.md",
        from: ".loom/AGENTS.md",
    },
    File {
        at: "pricing.json",
        from: "pricing.json",
    },
];

/// The subagent definitions a consumer copies at link time.
pub(crate) const AGENTS: File = File {
    at: "agents",
    from: ".claude/agents",
};

/// Payload a copy-mode install writes as files that linked mode does not
/// deliver to a consumer: `at` is the consumer path, `from` its source.
pub(crate) const OMITTED: &[File] = &[
    File {
        at: ".loom/CLAUDE.md",
        from: ".loom/CLAUDE.md",
    },
    File {
        at: ".loom/AGENTS.md",
        from: ".loom/AGENTS.md",
    },
    File {
        at: ".loom/pricing.json",
        from: "pricing.json",
    },
    File {
        at: ".loom/README.md",
        from: ".loom-README.md",
    },
    File {
        at: ".loom/credentials.md.example",
        from: ".loom/credentials.md.example",
    },
    File {
        at: ".loom/biome.jsonc",
        from: ".loom/biome.jsonc",
    },
    File {
        at: ".claude/README.md",
        from: ".claude/README.md",
    },
    File {
        at: ".claude/biome.jsonc",
        from: ".claude/biome.jsonc",
    },
    File {
        at: ".github/CONFIGURATION.md",
        from: ".github/CONFIGURATION.md",
    },
];

/// The directory a channel's version tree is reached through, without a
/// trailing slash.
pub(crate) fn channel_dir(link_root: &str, channel: &str) -> String {
    format!("{}/loom/{channel}", link_root.trim_end_matches('/'))
}

/// Whether `rel` (a path under [`Dir::from`]) belongs in the version tree.
/// Copy mode ships test suites and templates a host install does not.
pub(crate) fn in_version_tree(dir: &Dir, rel: &str, skip: &HashSet<String>) -> bool {
    let path = Path::new(rel);
    let first = path
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy());
    let name = path
        .file_name()
        .map(|c| c.to_string_lossy())
        .unwrap_or_default();
    match dir.from {
        "scripts" => first.as_deref() != Some("tests"),
        "hooks" => {
            first.as_deref() != Some("tests")
                && first.as_deref() != Some("example-context")
                && !name.ends_with(".template")
        }
        ".claude/commands/loom" => !skip.contains(&format!("{}/{}", dir.from, rel)),
        _ => true,
    }
}

/// The release this binary is: the `<version>` of its version tree.
pub(crate) fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// # Errors
///
/// `name` is not one of [`CHANNELS`].
pub(crate) fn validate_channel(name: &str) -> Result<()> {
    if CHANNELS.contains(&name) {
        return Ok(());
    }
    bail!("unknown channel {name:?}: expected one of {}", CHANNELS.join(", "))
}
