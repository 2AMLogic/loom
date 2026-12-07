//! `loom-daemon scratch` (#16718): the create side of session-owned scratch
//! directories. One verb, `dir <name>`: the one-command form of the hand
//! recipe in `defaults/docs/guard-hooks.md` → "Session-owned scratch
//! directories", so an agent that needs a directory outside the repo (a
//! private `CARGO_TARGET_DIR` above all) gets one it can prove it owns and
//! `rm -rf` at the end, instead of naming a path the guard must refuse to
//! delete.
//!
//! Contract: exit `0` with exactly one line on stdout — the absolute child
//! path, spelled out literally so it can be pasted into the `CARGO_TARGET_DIR=`
//! and `rm -rf` that follow (the rm-scope check fails closed on an unexpanded
//! variable). Exit `1` with nothing on stdout, the reason on stderr, and
//! nothing created or changed.
//!
//! The logic is [`crate::session_scratch`]; this file is argument parsing and
//! environment reading only. Not a shell port: brand-new logic, native per the
//! shell-language policy.

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::session_scratch;

#[derive(clap::Subcommand)]
pub(crate) enum ScratchCommand {
    /// Create (or reuse) this session's private directory
    /// `<scratch-root>/<session-id>/<NAME>` and print its absolute path.
    ///
    /// The session is the one `CLAUDE_CODE_SESSION_ID` names; the root is
    /// `LOOM_GUARD_SCRATCH_ROOT`, else `guards.scratchRoot` inside a Git worktree, else
    /// `$HOME/.cache/loom/session-scratch`. The ownership marker the rm-scope
    /// guard requires is written for the session dir. Nothing here deletes:
    /// removing the printed path stays the guard's decision, from the hook's
    /// own stdin. Exit 0 with one line on stdout; exit 1 with nothing on
    /// stdout and nothing changed when refused.
    Dir(DirArgs),
}

#[derive(clap::Args)]
pub(crate) struct DirArgs {
    /// What the directory is for: one path segment of letters, digits, `.`,
    /// `_` or `-` starting with a letter or digit, e.g. `cargo-target`.
    #[arg(value_name = "NAME")]
    name: String,

    /// Reference directory for `guards.scratchRoot` and the root's sanity
    /// screen. Defaults to the current directory. Outside Git, the root
    /// comes from the environment or the default under HOME.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
}

impl ScratchCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            Self::Dir(args) => args.run(),
        }
    }
}

impl DirArgs {
    fn run(self) -> Result<()> {
        let cwd = self
            .cwd
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let repo = session_scratch::repo_root_for(&cwd);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let env_root = std::env::var_os(session_scratch::ROOT_ENV);
        let session = std::env::var_os(session_scratch::SESSION_ENV);
        match session_scratch::create(
            repo.as_deref(),
            home.as_deref(),
            env_root.as_deref(),
            session.as_deref(),
            &self.name,
        ) {
            Ok(path) => {
                println!("{}", path.display());
                Ok(())
            }
            Err(err) => bail!("{err}"),
        }
    }
}
