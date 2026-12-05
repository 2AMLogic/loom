//! `loom-daemon linked-install <install|activate|list|prune>` and
//! `loom-daemon init --link` (linked install mode, #16399): install Loom once
//! per machine and let a consumer commit directory symlinks into it.
//!
//! The logic is [`crate::init::linked`]; `docs/design/linked-install-mode.md`
//! is the layout. `install.sh --host` and `install.sh --link` reach these
//! same verbs.
//!
//! Contract: a report goes to stdout, a refusal to stderr with exit `1`, and a
//! refused run leaves the link root and the workspace as it found them.

use std::path::Path;

use anyhow::Result;

use crate::init::linked::{self, consumer, host};
use crate::init::InstallMode;

#[derive(clap::Subcommand, Debug)]
pub(crate) enum LinkedCommand {
    /// Install this loom-daemon's release — its embedded payload and the
    /// binary itself — under <link-root>/loom/versions/<version>/, read-only.
    /// An installed version is verified, never rewritten.
    Install {
        /// The link root: the directory holding `loom/`.
        #[arg(long, value_name = "DIR", default_value = linked::DEFAULT_LINK_ROOT)]
        root: String,
        /// Also point this channel at the version, in the same step.
        #[arg(long, value_name = "CHANNEL")]
        channel: Option<String>,
        /// Print the tree and the channel pointer this would create, and
        /// change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Point a channel at an installed version. One rename, so a consumer
    /// never sees the channel without a version; rollback is the same
    /// command naming the previous version.
    Activate {
        #[arg(long, value_name = "DIR", default_value = linked::DEFAULT_LINK_ROOT)]
        root: String,
        /// An installed version, as `list` prints it.
        #[arg(long)]
        version: String,
        #[arg(long)]
        channel: String,
        /// Print the move this would make, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// List the installed versions and the channels pointing at them.
    List {
        #[arg(long, value_name = "DIR", default_value = linked::DEFAULT_LINK_ROOT)]
        root: String,
    },
    /// Remove every installed version no channel points at. A version any
    /// symlink under <link-root>/loom/ names is kept.
    Prune {
        #[arg(long, value_name = "DIR", default_value = linked::DEFAULT_LINK_ROOT)]
        root: String,
        /// Print what this would remove, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

impl LinkedCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            LinkedCommand::Install {
                root,
                channel,
                dry_run,
            } => {
                let report = host::install(Path::new(&root), channel.as_deref(), dry_run)?;
                let tree = report.tree.display();
                if report.already_installed {
                    println!(
                        "Version {} is already installed at {tree}, byte-identical to this release",
                        report.version
                    );
                } else if report.dry_run {
                    println!(
                        "Would install version {} ({} files, read-only) at {tree}",
                        report.version, report.files
                    );
                } else if report.installed {
                    println!(
                        "Installed version {} ({} files, read-only) at {tree}",
                        report.version, report.files
                    );
                }
                if let (Some(channel), Some(activation)) = (&channel, &report.activation) {
                    match activation {
                        host::Activation::Moved => {
                            let moved = report.activated.as_deref().unwrap_or(channel);
                            println!("Channel {moved} -> versions/{}", report.version);
                        }
                        host::Activation::Unchanged => {
                            println!(
                                "Channel {channel} already points at versions/{}",
                                report.version
                            );
                        }
                        host::Activation::Planned => {
                            println!(
                                "Would point channel {channel} at versions/{}",
                                report.version
                            );
                        }
                    }
                }
            }
            LinkedCommand::Activate {
                root,
                version,
                channel,
                dry_run,
            } => {
                let report = host::activate(Path::new(&root), &version, &channel, dry_run)?;
                let from = report.from.as_deref().unwrap_or("nothing");
                match report.activation {
                    host::Activation::Moved => {
                        println!(
                            "Channel {} moved to versions/{} (was {from})",
                            report.channel, report.version
                        );
                        println!(
                            "A loom-daemon that starts through this channel picks the version up \
                             on its next restart."
                        );
                    }
                    host::Activation::Unchanged => println!(
                        "Channel {} already points at versions/{}",
                        report.channel, report.version
                    ),
                    host::Activation::Planned => println!(
                        "Would move channel {} to versions/{} (it points at {from})",
                        report.channel, report.version
                    ),
                }
            }
            LinkedCommand::List { root } => {
                let versions = host::list(Path::new(&root))?;
                if versions.is_empty() {
                    println!("No Loom version is installed under {}", Path::new(&root).display());
                }
                for installed in versions {
                    let channels = if installed.channels.is_empty() {
                        "no channel".to_string()
                    } else {
                        installed.channels.join(", ")
                    };
                    println!("{}  [{channels}]", installed.version);
                }
            }
            LinkedCommand::Prune { root, dry_run } => {
                let report = host::prune(Path::new(&root), dry_run)?;
                for version in &report.removed {
                    let verb = if report.dry_run {
                        "Would remove"
                    } else {
                        "Removed"
                    };
                    println!("{verb} version {version}");
                }
                for version in &report.kept {
                    println!("Kept version {version} (a channel points at it)");
                }
                if report.removed.is_empty() && report.kept.is_empty() {
                    println!("No Loom version is installed under {}", Path::new(&root).display());
                }
            }
        }
        Ok(())
    }
}

/// `loom-daemon init --link[=<channel>] --link-root <dir> [PATH]`: deliver
/// the Loom payload as the layout's directory symlinks into a host channel
/// and run the consumer-owned half of an install around them.
pub(crate) fn run_init_link(
    workspace: &str,
    defaults: &str,
    force: bool,
    mode: InstallMode,
    dry_run: bool,
    channel: &str,
    link_root: &str,
) -> Result<()> {
    let opts = consumer::Options {
        link_root,
        channel,
        dry_run,
    };
    let report = match consumer::link(workspace, defaults, mode, force, &opts) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("\nFailed to link workspace: {e}");
            std::process::exit(1);
        }
    };

    let heading = if report.dry_run {
        "Would link"
    } else {
        "Linked"
    };
    println!("{heading} Loom workspace to the host install.");
    println!("  Workspace:  {workspace}");
    println!("  Link root:  {}", report.link_root);
    println!("  Channel:    {} (version {})", report.channel, report.version);
    println!("  Layout:     {}", linked::LAYOUT_VERSION);
    println!("\nDirectory symlinks ({}):", report.linked.len());
    for dir in linked::LINKS {
        println!(
            "  {} -> {}/{}",
            dir.at,
            linked::channel_dir(&report.link_root, &report.channel),
            dir.tree
        );
    }
    if !report.replaced.is_empty() {
        println!("\nPayload directories replaced by a link ({}):", report.replaced.len());
        for dir in &report.replaced {
            println!("  ! {dir}");
        }
    }
    if !report.removed.is_empty() {
        println!("\nCopy-mode payload removed ({}):", report.removed.len());
        for path in &report.removed {
            println!("  - {path}");
        }
    }
    if !report.kept.is_empty() {
        println!("\nPayload files kept, the consumer changed them ({}):", report.kept.len());
        for path in &report.kept {
            println!("  = {path}");
        }
        println!("\n  Remove them by hand if they are only copies from an earlier Loom release.");
    }
    if !report.warnings.is_empty() {
        println!("\nWarnings:");
        for warning in &report.warnings {
            println!("  ! {warning}");
        }
    }
    if !report.dry_run {
        let init = &report.init;
        println!(
            "\nConsumer-owned files: {} added, {} updated, {} preserved",
            init.added.len(),
            init.updated.len(),
            init.preserved.len()
        );
        for path in init.added.iter().chain(&init.updated) {
            println!("  + {path}");
        }
        if report.wired_hooks {
            println!("\nProject guard hooks wired into .claude/settings.json.");
        }
        println!("\nNothing under the link root was written.");
        println!("\nNext steps:");
        println!("  1. Commit the symlinks and the consumer-owned files: git add -A && git commit");
        println!(
            "  2. A new Loom release on this host changes nothing here: it moves the channel."
        );
    }
    Ok(())
}
